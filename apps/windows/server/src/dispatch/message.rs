//! 按消息类型分派：会话开关、按键、轮询、失焦上屏、选区 / 光标矩形 / 中英模式的通知。

use qingjian_platform::protocol::{
    CandidateHit, ClientMessage, Frame, KeyEvent, KeyOutcome, PROTOCOL_VERSION,
    SESSION_OPENED_SINCE, ServerMessage, SessionId,
};

use std::time::Instant;

use super::Router;
use super::key::Effect;
use super::session::SessionInfo;

impl Router {
    pub(super) fn dispatch(&mut self, message: ClientMessage) -> Option<ServerMessage> {
        match message {
            ClientMessage::OpenSession {
                session,
                app,
                protocol,
            } => {
                tracing::debug!(?session, app, protocol, "会话打开");
                if protocol != PROTOCOL_VERSION {
                    tracing::warn!(
                        ?session,
                        app,
                        dll = protocol,
                        server = PROTOCOL_VERSION,
                        "DLL 与 Server 的协议版本不同（应用还没重启、用着旧 DLL？），照常服务"
                    );
                }
                // 同一会话重开（DLL 断线重连）：从干净状态起，旧连接的语音 /
                // 待上屏文本 / 组句前缀一并作废，别落进重连后的文档。
                self.cancel_voice_focus_lost(session);
                if self.focused == Some(session) {
                    self.reset_composition();
                    self.focused = None;
                }
                self.sessions.insert(
                    session,
                    SessionInfo {
                        app,
                        private: false,
                        editable: None,
                        editable_false_streak: 0,
                        english: None,
                        vietnamese: None,
                        protocol,
                        grade: qingjian_platform::protocol::FieldGrade::Unknown,
                        generation: 0,
                    },
                );
                // 按键行为设置回一次，让 DLL 不必自己读配置文件。**只回给会读这条回包的 DLL**：
                // 更老的 DLL 的 `open` 是只写不读，多回一条会被它当成下一次 `Poll` 的应答而报错，
                // 那条连接就废了（老 DLL 在没重启的应用里还会活很久）。它们从 `ModeSync` 那一拍
                // 也能拿到同一份（新字段它直接忽略），只是慢一拍。
                (protocol >= SESSION_OPENED_SINCE).then(|| ServerMessage::SessionOpened {
                    session,
                    input: self.input_settings(session),
                })
            }
            ClientMessage::Key { session, event } => {
                self.note_ime_activity();
                Some(self.handle_key(session, event))
            }
            ClientMessage::Poll {
                session,
                grade,
                generation,
            } => {
                // 录音中只走 Poll：等级 / 代次随这一拍更新，代次变化
                // （切到另一个字段）或非确知普通（私密 / 未知）立即
                // 作废，同 SyncMode 逻辑；必须在 handle_poll 取待上屏
                // 文本之前，迟到文本才不会赶在作废前被这一拍交付出去。
                let prev_generation = self
                    .sessions
                    .get(&session)
                    .map_or(0, |info| info.generation);
                self.note_field_report(session, grade, generation);
                // Poll 期不发 SyncMode：同代次确知普通这一拍本身
                // 就是可编辑真值（DLL 侧 grade==Ordinary 只在前台
                // 且探针 700 ms 内确知非私密时成立），刷新新鲜期。
                // 否则长录音后 editable 停在开录前，交付后立刻再
                // 长按赶在 SyncMode 恢复前会被判过期丢弃（B18）。
                // 跨代次（换字段）的 Ordinary 不刷新：新字段证据
                // 不能给旧字段延寿、也不能凭一拍 Poll 立刻放行，
                // 等 SyncMode 同代次确认。Unknown/Private 不刷新。
                if grade == qingjian_platform::protocol::FieldGrade::Ordinary
                    && prev_generation != 0
                    && prev_generation == generation
                {
                    self.note_editable(session, true);
                }
                self.note_ime_activity();
                Some(self.handle_poll(session))
            }
            ClientMessage::Commit { session } => {
                // 焦点离开：可编辑标记清掉，正在录的语音立刻作废丢弃，
                // 结果绝不延迟落进下一个输入框。
                self.clear_editable(session);
                self.cancel_voice_focus_lost(session);
                let text = self.commit_raw_for(session);
                tracing::debug!(?session, ?text, "焦点离开，结束组句");
                Some(ServerMessage::Committed { session, text })
            }
            ClientMessage::Surrounding { session, text } => {
                tracing::trace!(?session, chars = text.chars().count(), "收到光标前文");
                self.set_surrounding(session, text);
                None
            }
            ClientMessage::Privacy { session, private } => {
                tracing::debug!(?session, private, "输入框私密状态");
                self.set_privacy(session, private);
                // 落进私密框：正在录的这一段立刻作废，录音不留。
                if private {
                    self.cancel_voice_for(session);
                }
                None
            }
            ClientMessage::Selection {
                session,
                request,
                text,
                rect,
            } => {
                self.note_ime_activity();
                Some(self.handle_selection(session, request, text, rect))
            }
            ClientMessage::PositionCandidates { session, rect } => {
                self.position_candidates(session, rect);
                None
            }
            ClientMessage::CandidateHit { session, hit } => {
                // 系统界面宿主里那扇窗在 DLL 进程里，点它 Server 的候选窗口看不到：
                // 换成与自绘窗点击同一个目标，走同一条选词 / 翻页链路。
                tracing::debug!(?session, ?hit, "进程内候选窗点击");
                if self.focused == Some(session) {
                    self.handle_candidate_mouse(super::CandidateMouse::Click(hit_target(hit)));
                }
                None
            }
            ClientMessage::HideCandidates { session } => {
                // 组句在 DLL 侧结束（应用终止组句 / 翻译评审失焦）：只收窗口；缓冲留给下一键的 Commit 清。
                // 只收候选窗，不动语音：右键按下本身可能让应用终止组句发来这条，
                // 在这里取消会把刚开始的录音掐掉、浮窗刚出现就消失。
                if self.focused == Some(session) {
                    self.end_translation();
                    self.cancel_prediction();
                    self.hide_candidate_window();
                }
                None
            }
            ClientMessage::ModeChanged {
                session,
                english,
                vietnamese,
            } => {
                tracing::debug!(?session, english, vietnamese, "输入模式");
                self.cancel_mouse_voice_if_focus_moved(session);
                self.handle_mode_changed(session, english, vietnamese);
                None
            }
            ClientMessage::SyncMode {
                session,
                editable,
                grade,
                generation,
            } => {
                // 三级上报落会话：代次变化 = 字段已换，录音立即作废；
                // 非确知普通（私密 / 未知）同样立即作废，不靠迟滞拖延
                // （双触发共用，见 note_field_report）。
                self.note_field_report(session, grade, generation);
                // 迟滞后的有效值：单次假值不作废录音、不关门控，
                // 连续两次假才算真离开输入框（见 note_editable）。
                let editable = self.note_editable(session, editable);
                if !editable {
                    // 光标不在输入框（桌面 / 网页空白处）：这个会话正在
                    // 录的立刻作废（别的会话的语音不受影响）。
                    self.cancel_voice_focus_lost(session);
                }
                // editable=false 的会话不抢占模式会话 / 活跃标记：
                // 桌面空白、网页非输入区、后台残留会话来取模式，
                // 不能把 mode_session 从真输入框（或语音中的会话）
                // 手里抢走，否则门控与 Final 落点都跟着错位。
                // 语音进行中非语音会话的 SyncMode 同样不抢占。
                if editable {
                    self.cancel_mouse_voice_if_focus_moved(session);
                }
                let voice_owner = self.voice.active_session();
                if editable && voice_owner.is_none_or(|owner| owner == session) {
                    self.activate_mode(session);
                    self.handle_ime_active();
                }
                Some(ServerMessage::ModeSync {
                    session,
                    english: Some(self.english),
                    vietnamese: Some(self.vietnamese_mode),
                    input: self.input_settings(session),
                    indicator: self.indicator_state(),
                })
            }
            ClientMessage::ImeSwitched { session } => {
                tracing::debug!(?session, "切成了别的输入法");
                self.clear_editable(session);
                self.cancel_voice_focus_lost(session);
                self.handle_ime_switched();
                None
            }
            ClientMessage::Indicator { session, command } => {
                tracing::debug!(?session, ?command, "任务栏图标菜单");
                // 语音中非语音会话不抢占模式会话（同 SyncMode）。
                if self
                    .voice
                    .active_session()
                    .is_none_or(|owner| owner == session)
                {
                    self.activate_mode(session);
                }
                self.handle_indicator(command);
                None
            }
            ClientMessage::VoiceKey {
                session,
                down,
                rect,
                anchor_only,
                grade,
                generation,
            } => {
                self.note_ime_activity();
                // 混版拦截：anchor_only 只认协议 >= 13 的会话。
                // 老 DLL 不会发真值；真发了（伪造 / 串话）直接丢，
                // 绝不凭它动浮窗锚点或误开录音。
                let protocol = self.sessions.get(&session).map_or(0, |info| info.protocol);
                if anchor_only && protocol < 13 {
                    tracing::warn!(?session, protocol, "旧协议会话发 anchor_only，丢弃");
                    return None;
                }
                // 原子触发（v15）：按下同条携带的等级 / 代次
                // 先有序落报再判开录（B18 冷点击落后拒绝）。
                // 只认协议 >= 15 的会话：老 DLL 不带字段走
                // 原已存值门控，旧协议伪造字段不落报、不
                // 绕过拒绝。锚点补发 / 松开不落报，绝不凭
                // 补发改字段状态或重开录音。
                if down && !anchor_only {
                    // v15 安全回归：真实 v15 非锚点按下必须
                    // 同条带完整有效等级 / 代次且落报成功，
                    // 否则禁止本次触发——绝不能忽略落报
                    // 失败、沿已存新鲜 Ordinary 开录。旧
                    // 协议带任何字段（伪造 / 半缺失）同样
                    // 禁止；旧协议无字段才走已存值门控
                    // （老 DLL 兼容）。松开 / 锚点不走这里，
                    // 不误收也不掐正在收尾的一段。
                    let accepted = match (grade, generation) {
                        (Some(grade), Some(generation)) if protocol >= 15 => {
                            self.note_atomic_voice_field(session, grade, generation)
                        }
                        (None, None) if protocol < 15 => true,
                        _ => false,
                    };
                    if !accepted {
                        tracing::warn!(
                            ?session,
                            protocol,
                            ?grade,
                            ?generation,
                            "voice trigger down rejected: atomic field report missing or invalid"
                        );
                        return None;
                    }
                }
                self.handle_voice_key(
                    session,
                    down,
                    rect,
                    anchor_only,
                    super::voice::VoiceTrigger::Keyboard,
                );
                None
            }
            ClientMessage::CloseSession { session } => {
                // 先摘会话再作废语音：组句前缀的上屏守卫随之不成立，
                // 不会挂到待上屏通道等同号会话重开时误上屏。
                self.sessions.remove(&session);
                if self.mode_session == Some(session) {
                    self.mode_session = None;
                }
                if self.focused == Some(session) {
                    self.reset_composition();
                    self.focused = None;
                }
                self.cancel_voice_for(session);
                self.flush_learning();
                tracing::debug!(?session, "会话关闭");
                None
            }
        }
    }

    /// 英文音标表里 `word` 的音标（大小写共用一份数据）；表没装或查不到就是 `None`。
    /// 这里不看 `[general] show_english_pronunciation`：那个只管候选框画不画，不影响发音。
    fn pronunciation(&self, word: &str) -> Option<&str> {
        let lowered = word.trim().to_ascii_lowercase();
        self.engine
            .english_pronunciations()
            .and_then(|table| table.pronunciation(&lowered))
    }

    fn handle_key(&mut self, session: SessionId, event: KeyEvent) -> ServerMessage {
        self.ensure_focus(session);
        self.pending_caret = None;
        self.notice = None;
        self.candidates.close_menu();
        if self.translation.is_some() {
            return self.handle_translation_review(session, &event);
        }
        // 发音快捷键（`[shortcut] pronounce`，缺省不绑定）取当前高亮的候选词。只在组句且有候选时
        // 接管，其余时候照常往下分派（没在组句的键归应用）。译文是英文词且能查到音标就按译文发音，
        // 否则按候选自己的音标发音；都没有只记日志，不改组句。
        if let Some(combo) = self.config.pronounce.filter(|combo| combo.matches(&event))
            && self.composing()
            && let Some(candidate) = self.layout_candidate(self.highlight)
        {
            let name = combo.label();
            let translation = self.engine.candidate_translation(&candidate.text);
            let translated = translation
                .as_ref()
                .and_then(|translation| translation.senses().first())
                .map(|sense| sense.text.trim());
            let translated_ipa = translated.and_then(|word| self.pronunciation(word));
            let own_ipa = self.pronunciation(&candidate.text);
            tracing::info!(
                word = candidate.text,
                ?translated,
                ?translated_ipa,
                ?own_ipa,
                "pronounce shortcut {name}: candidate translation and IPA"
            );
            // 有音标的优先：译文是英文词就读译文，否则读候选自己（英文候选）
            let word = translated
                .filter(|_| translated_ipa.is_some())
                .or_else(|| own_ipa.is_some().then_some(candidate.text.as_str()));
            if let Some(word) = word {
                crate::speech::speak(word);
            } else {
                tracing::info!("pronounce shortcut {name}: no IPA, not speaking");
            }
            return ServerMessage::KeyResult {
                session,
                outcome: KeyOutcome::Consumed,
                commit: None,
                frame: self.current_frame(),
                english: None,
                caret: None,
            };
        }
        if self.engine.composition().is_empty()
            && !self.panel_open()
            && self.matches_translate_panel_combo(&event)
            && self.open_translate_panel()
        {
            tracing::debug!(?session, "translate panel opened by shortcut");
            let shown = self.self_drawn_frame();
            self.reconcile_candidates(&shown);
            return ServerMessage::KeyResult {
                session,
                outcome: KeyOutcome::Consumed,
                commit: None,
                frame: self.current_frame(),
                english: None,
                caret: None,
            };
        }
        if self.config.cloud_enabled
            && self.engine.composition().is_empty()
            && !self.panel_open()
            && self.engine.prediction_enabled()
            && self.matches_translate_combo(&event)
        {
            self.selection_seq += 1;
            self.pending_selection = Some(self.selection_seq);
            tracing::debug!(
                ?session,
                request = self.selection_seq,
                "翻译选中文字：请 DLL 读选区"
            );
            return ServerMessage::RequestSelection {
                session,
                request: self.selection_seq,
            };
        }
        let (commit, outcome) = match self.apply_key(&event) {
            Effect::Changed(commit) => {
                if !event.modifiers.vietnamese_mode {
                    self.recompose();
                }
                (commit, KeyOutcome::Consumed)
            }
            Effect::Navigated => (None, KeyOutcome::Consumed),
            Effect::Passthrough => (None, KeyOutcome::Passthrough),
        };
        // 点击上屏的字还没等到轮询就来了键：接在这次结果前面，免得丢
        // 语音待上屏文本同样接在前面（取走时复核时效 / 落点）。
        let pending = self.take_voice_pending(session).unwrap_or_default()
            + &self.take_clicked(session).unwrap_or_default();
        let commit = match (pending.is_empty(), commit) {
            (false, commit) => Some(pending + commit.as_deref().unwrap_or_default()),
            (true, commit) => commit,
        };
        // 选词没选完一段拼音时 Core 把词留在组句里、上屏文本是空串：不让 DLL 结束组句
        let commit = commit.filter(|text| !text.is_empty());
        self.poll_prediction();
        self.engine.tick_panel_translation(Instant::now());
        // 自绘窗吃未降级的帧；发给 DLL 的那份按老协议降级（见 composed 的 current_frame）
        let shown = self.self_drawn_frame();
        self.reconcile_candidates(&shown);
        ServerMessage::KeyResult {
            session,
            outcome,
            commit,
            frame: self.current_frame(),
            english: None,
            caret: self.pending_caret.take(),
        }
    }

    /// 云联想轮询：聚焦会话拉一次异步结果回最新一帧，否则回空帧。释义兜底与本地整句模型也借这个节拍收。
    fn handle_poll(&mut self, session: SessionId) -> ServerMessage {
        self.tick();
        let learned = self.engine.poll_glosses();
        if learned > 0 {
            tracing::info!(learned, "释义兜底写入个人释义表");
        }
        let frame = if self.focused == Some(session) {
            self.poll_prediction();
            self.engine.tick_panel_translation(Instant::now());
            let shown = self.self_drawn_frame();
            self.reconcile_candidates(&shown);
            self.current_frame()
        } else {
            Frame::default()
        };
        // 语音最终文本挂在 voice_pending 通道上（取走复核时效 / 落点），
        // 候选点击在 clicked；tick 里 advance_voice 已先推进一拍。
        let pending = self.take_voice_pending(session).unwrap_or_default()
            + &self.take_clicked(session).unwrap_or_default();
        let commit = (!pending.is_empty()).then_some(pending);
        ServerMessage::Update {
            session,
            frame,
            commit,
            voice_active: self.voice_active_for(session),
        }
    }
}

/// 协议里的点击目标换成渲染器的目标：两边值一一对应，选中后走同一条 `handle_click`。
fn hit_target(hit: CandidateHit) -> qingjian_render::HitTarget {
    match hit {
        CandidateHit::Candidate(offset) => qingjian_render::HitTarget::Candidate(offset),
        CandidateHit::Translation { candidate, sense } => {
            qingjian_render::HitTarget::Translation { candidate, sense }
        }
        CandidateHit::Page(step) => qingjian_render::HitTarget::Page(step),
    }
}
