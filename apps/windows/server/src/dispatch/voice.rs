//! Router 的语音接入：触发键按下 / 抬起、最终文本上屏、配置装配。
//!
//! 状态机本体在 [`crate::voice`]；这里管它与会话 / 组句 / Engine 的关系：
//! 私密会话不触发，组句中触发先把拼音原样落定（接在语音文本前面一起交回），
//! 最终文本经 `Engine::commit_voice` 记历史后挂到 `clicked` 同一条待上屏通道，
//! DLL 下一拍 `Poll` 取走。模型缺失等不可用原因记进状态（设置页下一批读）。
//!
//! 提示浮窗复用候选窗口通道：合成一帧只有 preedit 行的深色横排 [`Frame`]
//! （「🎙 请开始说话」/ Partial /「识别中…」）经 `CandidateSink::show` 摆到
//! 触发时光标矩形下方，不新开窗口类型；上屏 / 出错 / 作废后收起。

use qingjian_platform::protocol::{Frame, PreeditKind, PreeditSegment, ScreenRect, SessionId};
use qingjian_platform::{Appearance, LayoutMode, UserDirs, VoiceConfig};

use super::Router;
use crate::voice::{VoiceOutcome, build_transcriber, unavailable_reason};

impl Router {
    /// 按 `[voice]` 装配 / 重构造识别方（启动时 main 调、热加载配置变了调，
    /// 仿 `attach_cloud`）。正在进行的一段先作废。
    pub fn configure_voice(&mut self, config: &VoiceConfig, user: Option<&UserDirs>) {
        self.voice.set_transcriber(build_transcriber(config, user));
        self.refresh_voice_prompt();
        self.voice_user_dirs = user.cloned();
    }

    /// DLL 报来触发键按下 / 抬起（协议 `VoiceKey`）。
    pub(super) fn handle_voice_key(
        &mut self,
        session: SessionId,
        down: bool,
        rect: Option<ScreenRect>,
    ) {
        if down {
            if rect.is_some() {
                self.voice_prompt_rect = rect;
            }
            self.voice_key_down(session);
        } else {
            self.voice.key_up(session);
        }
        self.refresh_voice_prompt();
    }

    /// 把提示浮窗同步到状态机当前该显示的文字（按下 / 松开 / 每拍推进后调）：
    /// 文字没变不重画；不在语音中收起。没有锚点（老 DLL 没报 rect 且没组句过）
    /// 就不摆，语音本身不受影响。
    fn refresh_voice_prompt(&mut self) {
        let text = self.voice.prompt_text();
        if text == self.voice_prompt_shown {
            if text.is_none() {
                // 没开始成（私密 / 模型缺失）：按下时记的锚点别留给下一段。
                self.voice_prompt_rect = None;
            }
            return;
        }
        match text {
            Some(text) => {
                let Some(rect) = self.voice_prompt_rect.or(self.last_rect) else {
                    return;
                };
                let frame = Frame {
                    preedit: vec![PreeditSegment {
                        text: text.clone(),
                        kind: PreeditKind::Typed,
                    }],
                    // 提示文字不是组句：不画光标（真机见文字后白色竖条）。
                    hide_cursor: true,
                    layout: LayoutMode::Horizontal,
                    appearance: Appearance::Dark,
                    ..Frame::default()
                };
                let mode = self.input_mode();
                self.candidates.show(frame, mode, rect, None);
                // 浮窗占了候选窗：清掉候选的已显示记录，免得 reconcile 以为
                // 候选还画着（unchanged 不重画）或收尾时误判不收浮窗。
                self.last_shown = None;
                self.voice_prompt_shown = Some(text);
            }
            None => {
                self.voice_prompt_shown = None;
                self.voice_prompt_rect = None;
                // 浮窗显示期间候选窗归浮窗（reconcile 让路、last_shown 已清），
                // 收尾无条件收；之后组句的 reconcile 会按新帧重画候选。
                self.candidates.hide();
            }
        }
    }

    fn voice_key_down(&mut self, session: SessionId) {
        // 会话不在了（断连残留）或落在私密 / 密码框：不录音。DLL 侧已拦一道，
        // 这里是第二道，私密状态以 `Privacy` 消息记下的为准。
        let Some(info) = self.sessions.get(&session) else {
            return;
        };
        if info.private {
            tracing::debug!(?session, "私密输入框不触发语音");
            return;
        }
        if !self.config.voice.enabled || self.config.voice.effective_hotkey().is_none() {
            return;
        }
        if !self.voice.available() {
            if let Some(reason) =
                unavailable_reason(&self.config.voice, self.voice_user_dirs.as_ref(), false)
            {
                self.voice.set_status(reason);
            }
            return;
        }
        // 组句中触发：先把拼音原样落定，接在语音文本前面一起交回 DLL，
        // 免得组句缓冲与语音上屏互相踩（`commit_voice` 不碰缓冲区）。
        let prefix = if self.focused == Some(session) && self.composing() {
            let raw = self.commit_raw_for(session);
            self.focused = Some(session);
            raw
        } else {
            None
        };
        if self.voice.key_down(session) {
            self.voice_prefix = prefix.map(|text| (session, text));
            self.ensure_focus(session);
        } else if let Some(text) = prefix {
            // 没开始成（录音开不起来）：落定的拼音照样交回，别丢字。
            self.deliver_voice_text(session, text);
        }
    }

    /// 推进语音状态机一拍（工人循环 `tick` 与 DLL `Poll` 都调）：
    /// 最终文本上屏，失败只记状态；组句落定的前缀无论成败都交回。
    pub(super) fn advance_voice(&mut self) {
        let Some(outcome) = self.voice.advance() else {
            // 还在说话 / 等结果：Partial 变了就刷新浮窗。
            self.refresh_voice_prompt();
            return;
        };
        // 这一段结束了（上屏或出错）：先收提示浮窗。
        self.refresh_voice_prompt();
        match outcome {
            VoiceOutcome::Final { session, text } => {
                let prefix = self.take_voice_prefix(session);
                // 会话已关（应用退了）：文本没处落，丢弃并记一笔，别落进别的会话。
                if !self.sessions.contains_key(&session) {
                    tracing::debug!(?session, "语音会话已关，最终文本丢弃");
                    return;
                }
                let committed = self.engine.commit_voice(&text);
                self.deliver_voice_text(session, prefix + &committed);
            }
            VoiceOutcome::Failed { session } => {
                let prefix = self.take_voice_prefix(session);
                if !prefix.is_empty() && self.sessions.contains_key(&session) {
                    self.deliver_voice_text(session, prefix);
                }
            }
        }
    }

    /// 作废这个会话的语音（私密变真、会话关闭时调）。
    pub(super) fn cancel_voice_for(&mut self, session: SessionId) {
        self.voice.cancel_for(session);
        self.refresh_voice_prompt();
        if self
            .voice_prefix
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            // 前缀是用户已敲的拼音：会话还在就交回，关了就丢。
            let prefix = self.take_voice_prefix(session);
            if self.sessions.contains_key(&session) {
                self.deliver_voice_text(session, prefix);
            }
        }
    }

    /// 这个会话正在语音中（下发 `InputSettings.voice_active` / `Update.voice_active`）。
    pub(super) fn voice_active_for(&self, session: SessionId) -> bool {
        self.voice.is_active_for(session)
    }

    /// 任一会话正在语音中（工人循环加密节拍用）。
    pub(super) fn voice_active(&self) -> bool {
        self.voice.is_active()
    }

    fn take_voice_prefix(&mut self, session: SessionId) -> String {
        if self
            .voice_prefix
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.voice_prefix
                .take()
                .map(|(_, text)| text)
                .unwrap_or_default()
        } else {
            String::new()
        }
    }

    /// 把语音上屏文本挂到待上屏通道（与鼠标点选同一条 `clicked`），
    /// DLL 下一拍 `Poll` 经 `Update.commit` 取走；赶在轮询前敲了键就接在按键结果前面。
    fn deliver_voice_text(&mut self, session: SessionId, text: String) {
        if text.is_empty() {
            return;
        }
        let pending = self.take_clicked(session).unwrap_or_default() + &text;
        self.clicked = Some((session, pending));
    }
}
