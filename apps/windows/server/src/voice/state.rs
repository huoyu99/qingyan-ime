//! 语音状态机：触发按下开录音 + 识别，松开收尾，最终文本交回 Router 上屏。
//!
//! 纯逻辑部分（状态转移、事件处理）不碰 WASAPI 与真模型：识别方是
//! [`Transcriber`]、录音是 [`Recorder`]，测试里都用假实现。Router 在工人线程上
//! 持有它，`tick` / `Poll` 时调 [`VoiceSession::advance`] 推进：把录音通道里的
//! 采样喂给识别方、取识别事件。`Partial` 存进状态供提示浮窗实时显示，
//! `Final` 交回上屏，`Error` 记状态不交文本。

use std::sync::mpsc::{self, Receiver, TryRecvError};

use qingjian_core::{NoTranscriber, Transcriber, TranscriptEvent};
use qingjian_platform::protocol::SessionId;

use super::recorder::{RecordEvent, Recorder, SAMPLE_RATE, default_recorder};

/// 一段语音的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 没在说话。
    Idle,

    /// 按住触发键录音中。
    Recording { session: SessionId },

    /// 已松开，等录音尾巴交完 + 识别出最终结果。
    Finishing { session: SessionId },
}

/// 一段语音收尾后交回 Router 的事。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceOutcome {
    /// 最终文本，Router 经 `Engine::commit_voice` 上屏到这个会话。
    Final { session: SessionId, text: String },

    /// 这一段失败了（模型缺失、没麦克风、没听清……）：不交文本，原因已记进状态。
    Failed { session: SessionId },
}

/// 语音会话：识别方 + 录音 + 状态机，Router 持有一份。
pub struct VoiceSession {
    transcriber: Box<dyn Transcriber>,
    recorder: Box<dyn Recorder>,
    phase: Phase,
    /// 录音线程的事件通道；没在录时为 `None`。
    record_events: Option<Receiver<RecordEvent>>,
    /// 录音线程已停（尾巴交完了），可以调识别方的 `finish`。
    recorder_stopped: bool,
    /// 已调过识别方的 `finish`，别重复调。
    finish_sent: bool,
    /// 最近一次 `Partial` 文本（提示浮窗说话中实时显示）。
    partial: String,
    /// 录音中先到的最终事件（识别方提前收尾）：先存着，松开后才交付，
    /// 免得用户还按着触发键文本就上屏、松开那记又无处安放。
    pending_terminal: Option<TranscriptEvent>,
    /// 最近一次给用户看的状态（模型缺失、录音失败等）；设置页 / 状态浮窗下一批读它。
    status: Option<String>,
}

impl Default for VoiceSession {
    fn default() -> Self {
        Self::new(Box::new(NoTranscriber), default_recorder())
    }
}

impl VoiceSession {
    pub fn new(transcriber: Box<dyn Transcriber>, recorder: Box<dyn Recorder>) -> Self {
        Self {
            transcriber,
            recorder,
            phase: Phase::Idle,
            record_events: None,
            recorder_stopped: false,
            finish_sent: false,
            partial: String::new(),
            pending_terminal: None,
            status: None,
        }
    }

    /// 换识别方（启动装配、配置热加载重构造）：正在进行的一段先作废。
    pub fn set_transcriber(&mut self, transcriber: Box<dyn Transcriber>) {
        self.cancel();
        self.transcriber = transcriber;
    }

    /// 识别方现在能不能用（离线模型装好了 / 云端配好了）。
    pub fn available(&self) -> bool {
        self.transcriber.available()
    }

    /// 这个会话正在录音或等最终结果。
    pub fn is_active_for(&self, session: SessionId) -> bool {
        matches!(
            self.phase,
            Phase::Recording { session: owner } | Phase::Finishing { session: owner }
                if owner == session
        )
    }

    /// 任一会话正在语音中（工人循环据此加密 `tick`，采样与结果别等太久）。
    pub fn is_active(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// 提示浮窗现在该显示的文字；不在语音中为 `None`（Router 据此收浮窗）。
    /// 按住说话：有 Partial 显示 Partial（🎙 前缀），还没有显示「请开始说话」；
    /// 松开等结果：Partial 非空仍显示它，否则「识别中…」。
    pub fn prompt_text(&self) -> Option<String> {
        match self.phase {
            Phase::Idle => None,
            Phase::Recording { .. } if self.partial.is_empty() => Some("🎙 请开始说话".to_owned()),
            Phase::Finishing { .. } if self.partial.is_empty() => Some("识别中…".to_owned()),
            Phase::Recording { .. } | Phase::Finishing { .. } => {
                Some(format!("🎙 {}", self.partial))
            }
        }
    }

    /// 最近一次给用户看的状态；没有为 `None`。
    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    /// 记一条给用户看的状态（模型缺失等触发前就能定的事，Router 记进来）。
    pub fn set_status(&mut self, status: String) {
        tracing::warn!(%status, "语音状态");
        self.status = Some(status);
    }

    /// 触发键按下：开录音 + 识别。返回是否真的开始了。
    ///
    /// 已经在说话（自动重复、另一会话抢触发）直接忽略；识别方不可用（模型还没下载）
    /// 不开录音，原因由 Router 记进状态（它知道模型目录在哪）。
    pub fn key_down(&mut self, session: SessionId) -> bool {
        if self.phase != Phase::Idle {
            return false;
        }
        if !self.transcriber.available() {
            return false;
        }
        let (sender, receiver) = mpsc::channel();
        if let Err(error) = self.recorder.start(sender) {
            self.set_status(error);
            return false;
        }
        self.record_events = Some(receiver);
        self.recorder_stopped = false;
        self.finish_sent = false;
        self.partial.clear();
        self.status = None;
        self.transcriber.start(SAMPLE_RATE);
        self.phase = Phase::Recording { session };
        tracing::debug!(?session, "语音开始");
        true
    }

    /// 触发键松开：停录音，等尾巴交完再 `finish`（见 [`Self::advance`]）。
    /// 不是这个会话在说话、或已经松开过，都忽略。
    pub fn key_up(&mut self, session: SessionId) {
        if self.phase != (Phase::Recording { session }) {
            return;
        }
        self.recorder.stop();
        self.phase = Phase::Finishing { session };
        tracing::debug!(?session, "语音松开，等最终结果");
    }

    /// 作废当前一段（私密框、会话关闭、配置关掉语音）：停录音、丢识别，不交文本。
    pub fn cancel(&mut self) {
        if self.phase == Phase::Idle {
            return;
        }
        self.recorder.stop();
        self.transcriber.cancel();
        self.reset();
        tracing::debug!("语音作废");
    }

    /// 只作废这个会话的一段；别的会话在说话不受影响。
    pub fn cancel_for(&mut self, session: SessionId) {
        if self.is_active_for(session) {
            self.cancel();
        }
    }

    /// 推进一拍：喂采样、取识别事件。这一段收尾时交回结果，否则 `None`。
    pub fn advance(&mut self) -> Option<VoiceOutcome> {
        let session = match self.phase {
            Phase::Idle => return None,
            Phase::Recording { session } | Phase::Finishing { session } => session,
        };
        self.drain_recorder(session);
        if self.phase == Phase::Idle {
            // 录音出错已在 drain 里收尾
            return Some(VoiceOutcome::Failed { session });
        }
        // 松开后等录音尾巴交完才 finish，免得最后一截话被截掉。
        if matches!(self.phase, Phase::Finishing { .. })
            && self.recorder_stopped
            && !self.finish_sent
        {
            self.finish_sent = true;
            self.transcriber.finish();
        }
        // 松开后先交付录音中暂存的最终事件。
        if matches!(self.phase, Phase::Finishing { .. })
            && let Some(event) = self.pending_terminal.take()
        {
            return Some(self.finish_with(session, event));
        }
        while let Some(event) = self.transcriber.poll() {
            match event {
                TranscriptEvent::Partial(text) => {
                    if text != self.partial {
                        tracing::debug!(chars = text.chars().count(), "语音 Partial");
                        self.partial = text;
                    }
                }
                terminal @ (TranscriptEvent::Final(_) | TranscriptEvent::Error(_)) => {
                    if matches!(self.phase, Phase::Recording { .. }) {
                        self.pending_terminal = Some(terminal);
                        break;
                    }
                    return Some(self.finish_with(session, terminal));
                }
            }
        }
        None
    }

    /// 把录音通道里攒的采样都喂给识别方；录音出错就收尾这一段。
    fn drain_recorder(&mut self, session: SessionId) {
        let Some(receiver) = &self.record_events else {
            return;
        };
        loop {
            match receiver.try_recv() {
                Ok(RecordEvent::Samples(samples)) => {
                    if !samples.is_empty() {
                        self.transcriber.feed(&samples);
                    }
                }
                Ok(RecordEvent::Error(message)) => {
                    self.transcriber.cancel();
                    self.set_status(message);
                    self.reset();
                    tracing::debug!(?session, "语音录音出错收尾");
                    return;
                }
                Ok(RecordEvent::Stopped) => {
                    self.recorder_stopped = true;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    // 线程没交 Stopped 就走了：当已停处理，finish 照常发，
                    // 识别方拿已喂的采样出结果，别把这一段挂死。
                    self.recorder_stopped = true;
                    return;
                }
            }
        }
    }

    /// 最终事件收尾这一段：停录音、清状态，交回结果。
    fn finish_with(&mut self, session: SessionId, event: TranscriptEvent) -> VoiceOutcome {
        self.recorder.stop();
        match event {
            TranscriptEvent::Final(text) => {
                self.reset();
                VoiceOutcome::Final { session, text }
            }
            TranscriptEvent::Error(message) => {
                self.set_status(message);
                self.reset();
                VoiceOutcome::Failed { session }
            }
            TranscriptEvent::Partial(_) => unreachable!("只有最终事件走这里"),
        }
    }

    fn reset(&mut self) {
        self.phase = Phase::Idle;
        self.record_events = None;
        self.recorder_stopped = false;
        self.finish_sent = false;
        self.partial.clear();
        self.pending_terminal = None;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::mpsc::Sender;

    use super::*;

    /// 假识别方：记调用，事件由测试预置；`finish` 后才放行 Final / Error。
    #[derive(Default)]
    struct FakeTranscriber {
        available: bool,
        started: usize,
        fed_samples: usize,
        finished: usize,
        cancelled: usize,
        events: VecDeque<TranscriptEvent>,
    }

    impl Transcriber for FakeTranscriber {
        fn available(&self) -> bool {
            self.available
        }

        fn start(&mut self, sample_rate: u32) {
            assert_eq!(sample_rate, SAMPLE_RATE);
            self.started += 1;
        }

        fn feed(&mut self, samples: &[i16]) {
            self.fed_samples += samples.len();
        }

        fn finish(&mut self) {
            self.finished += 1;
        }

        fn cancel(&mut self) {
            self.cancelled += 1;
            self.events.clear();
        }

        fn poll(&mut self) -> Option<TranscriptEvent> {
            self.events.pop_front()
        }
    }

    /// 假录音：`start` 记下通道，测试往里塞采样；`stop` 发 Stopped。
    #[derive(Default)]
    struct FakeRecorder {
        sender: Option<Sender<RecordEvent>>,
        fail_start: Option<String>,
    }

    impl Recorder for FakeRecorder {
        fn start(&mut self, events: Sender<RecordEvent>) -> Result<(), String> {
            if let Some(error) = &self.fail_start {
                return Err(error.clone());
            }
            self.sender = Some(events);
            Ok(())
        }

        fn stop(&mut self) {
            if let Some(sender) = self.sender.take() {
                let _ = sender.send(RecordEvent::Stopped);
            }
        }
    }

    fn session_with(
        transcriber: FakeTranscriber,
        recorder: FakeRecorder,
    ) -> (VoiceSession, SessionId) {
        (
            VoiceSession::new(Box::new(transcriber), Box::new(recorder)),
            SessionId(1),
        )
    }

    fn available_transcriber(events: Vec<TranscriptEvent>) -> FakeTranscriber {
        FakeTranscriber {
            available: true,
            events: events.into(),
            ..FakeTranscriber::default()
        }
    }

    #[test]
    fn hold_and_release_commits_final_once() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Final("开饭了".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        assert!(voice.is_active_for(session));
        // 自动重复的按下忽略
        assert!(!voice.key_down(session));
        assert_eq!(voice.advance(), None);
        voice.key_up(session);
        // 重复松开忽略
        voice.key_up(session);
        assert_eq!(
            voice.advance(),
            Some(VoiceOutcome::Final {
                session,
                text: "开饭了".to_owned(),
            })
        );
        assert!(!voice.is_active());
        // 收尾后不再有结果
        assert_eq!(voice.advance(), None);
    }

    #[test]
    fn unavailable_transcriber_does_not_start() {
        let (mut voice, session) =
            session_with(FakeTranscriber::default(), FakeRecorder::default());
        assert!(!voice.key_down(session));
        assert!(!voice.is_active());
    }

    #[test]
    fn recorder_failure_reports_status() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![]),
            FakeRecorder {
                fail_start: Some("没有麦克风".to_owned()),
                ..FakeRecorder::default()
            },
        );
        assert!(!voice.key_down(session));
        assert_eq!(voice.status(), Some("没有麦克风"));
        assert!(!voice.is_active());
    }

    #[test]
    fn error_event_fails_without_text() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Error("没听清".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        voice.key_up(session);
        assert_eq!(voice.advance(), Some(VoiceOutcome::Failed { session }));
        assert_eq!(voice.status(), Some("没听清"));
        assert!(!voice.is_active());
    }

    #[test]
    fn cancel_discards_and_other_session_is_ignored() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Final("不该上屏".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        // 别的会话松开 / 作废都不影响这一段
        voice.key_up(SessionId(2));
        voice.cancel_for(SessionId(2));
        assert!(voice.is_active_for(session));
        voice.cancel_for(session);
        assert!(!voice.is_active());
        assert_eq!(voice.advance(), None);
    }

    #[test]
    fn key_up_without_down_is_ignored() {
        let (mut voice, session) =
            session_with(available_transcriber(vec![]), FakeRecorder::default());
        voice.key_up(session);
        assert!(!voice.is_active());
        assert_eq!(voice.advance(), None);
    }

    #[test]
    fn partial_does_not_commit() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![
                TranscriptEvent::Partial("开".to_owned()),
                TranscriptEvent::Partial("开饭".to_owned()),
            ]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        assert_eq!(voice.advance(), None);
        assert!(voice.is_active_for(session));
        voice.cancel();
    }

    #[test]
    fn prompt_text_follows_phase_and_partial() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Partial("今天".to_owned())]),
            FakeRecorder::default(),
        );
        assert_eq!(voice.prompt_text(), None);
        assert!(voice.key_down(session));
        assert_eq!(voice.prompt_text().as_deref(), Some("🎙 请开始说话"));
        assert_eq!(voice.advance(), None);
        assert_eq!(voice.prompt_text().as_deref(), Some("🎙 今天"));
        voice.key_up(session);
        assert_eq!(voice.prompt_text().as_deref(), Some("🎙 今天"));
        voice.cancel();
        assert_eq!(voice.prompt_text(), None);
    }

    #[test]
    fn prompt_text_finishing_without_partial_shows_recognizing() {
        let (mut voice, session) =
            session_with(available_transcriber(vec![]), FakeRecorder::default());
        assert!(voice.key_down(session));
        voice.key_up(session);
        assert_eq!(voice.prompt_text().as_deref(), Some("识别中…"));
        voice.cancel();
        assert_eq!(voice.prompt_text(), None);
    }
}
