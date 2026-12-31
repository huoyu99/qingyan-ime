//! 语音状态机：触发按下开录音 + 识别，松开收尾，最终文本交回 Router 上屏。
//!
//! 纯逻辑部分（状态转移、事件处理）不碰 WASAPI 与真模型：识别方是
//! [`Transcriber`]、录音是 [`Recorder`]，测试里都用假实现。Router 在工人线程上
//! 持有它，`tick` / `Poll` 时调 [`VoiceSession::advance`] 推进：把录音通道里的
//! 采样喂给识别方、取识别事件。`Partial` 存进状态供提示浮窗实时显示，
//! `Final` 交回上屏，`Error` 记状态不交文本。

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use qingjian_core::{NoTranscriber, Transcriber, TranscriptEvent};
use qingjian_platform::protocol::SessionId;

use super::recorder::{RecordEvent, Recorder, SAMPLE_RATE, default_recorder};

/// 一段录音最长多久：触发松开事件丢了（钩子被系统移除、键抬起没送到）时
/// 到点自动收尾，免得麦克风一直开着、状态机永远停在录音中。
const MAX_RECORDING: Duration = Duration::from_secs(90);

/// 松开后等最终结果最长多久（下限）：识别方挂死 / 事件丢了时到点作废这一段，
/// 免得浮窗永远停在「识别中…」、后续触发全被忽略。实际超时按录音时长缩放，
/// 见 [`finish_timeout_for`]：长录音整段解码本来就久，固定 20 秒会把
/// 90 秒录音的正常 Final 当超时作废。
const FINISH_TIMEOUT: Duration = Duration::from_secs(20);

/// 这一段的收尾超时：`max(20 秒, 录音时长 × 0.5)`。90 秒上限录音给 45 秒，
/// 短句仍是 20 秒下限，不让挂死的识别方把浮窗多挂。
fn finish_timeout_for(recording: Duration) -> Duration {
    FINISH_TIMEOUT.max(recording / 2)
}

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
    /// 这一段收到过采样块（静音判定前提；单测假录音不发采样时不判）。
    heard_samples: bool,
    /// 这一段有声采样累计数（RMS 过阈值的块）：全程无声时识别方给的
    /// 「./我/the」是静音幻听，Partial 不显示、Final 不上屏。只一记
    /// 点击/咳嗽不算说话，要累计够时长（见 MIN_VOICED_SAMPLES）。
    voiced_samples: usize,
    /// 录音中先到的 `Final`（识别方提前收尾）：先存着，松开后才交付，
    /// 免得用户还按着触发键文本就上屏、松开那记又无处安放。
    /// `Error` 不暂存：录音中一到就立即交付停录音（见 [`Self::advance`]），
    /// 免得麦克风对着已失败的一段继续开、用户还以为在录。
    pending_terminal: Option<TranscriptEvent>,
    /// 最近一次给用户看的状态（模型缺失、录音失败等）；设置页 / 状态浮窗下一批读它。
    status: Option<String>,
    /// 当前阶段开始的时刻（录音上限 / 收尾超时判定）；不在语音中为 `None`。
    phase_since: Option<Instant>,
    /// 这一段的收尾超时，进 `Finishing` 时按录音时长算好（见
    /// [`finish_timeout_for`]）；不在收尾阶段为下限值，无意义。
    finish_timeout: Duration,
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
            heard_samples: false,
            voiced_samples: 0,
            pending_terminal: None,
            status: None,
            phase_since: None,
            finish_timeout: FINISH_TIMEOUT,
        }
    }

    /// 换识别方（启动装配、配置热加载重构造）：正在进行的一段先作废。
    pub fn set_transcriber(&mut self, transcriber: Box<dyn Transcriber>) {
        self.cancel();
        self.transcriber = transcriber;
    }

    /// 换录音实现（测试注入假录音）：正在进行的一段先作废。
    pub fn set_recorder(&mut self, recorder: Box<dyn Recorder>) {
        self.cancel();
        self.recorder = recorder;
    }

    /// 识别方现在能不能用（离线模型装好了 / 云端配好了）。
    pub fn available(&self) -> bool {
        self.transcriber.available()
    }

    /// 空闲时自愈识别方（worker 死了重建）：available 门控挡在
    /// start 前面，不先 recover 死了就永远唤不起（B18）。
    pub fn recover_if_idle(&mut self) {
        if self.phase == Phase::Idle {
            self.transcriber.recover();
        }
    }

    /// 这个会话正在录音或等最终结果。
    pub fn is_active_for(&self, session: SessionId) -> bool {
        matches!(
            self.phase,
            Phase::Recording { session: owner } | Phase::Finishing { session: owner }
                if owner == session
        )
    }

    /// 这个会话已松开、正在等最终结果（Finishing）：Router 据此
    /// 记住再按下仍按住的触发，交付后立即开新段。
    pub fn is_finishing_for(&self, session: SessionId) -> bool {
        self.phase == Phase::Finishing { session }
    }

    /// 正在语音中的会话；不在语音中为 `None`。
    pub fn active_session(&self) -> Option<SessionId> {
        match self.phase {
            Phase::Idle => None,
            Phase::Recording { session } | Phase::Finishing { session } => Some(session),
        }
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
                // 长句只显示尾部：浮窗宽度有限，整句塞进去后面的字
                // 被裁掉，看起来像冻在前面不动（真机）。全文松开上屏。
                const TAIL_CHARS: usize = 28;
                let count = self.partial.chars().count();
                if count > TAIL_CHARS {
                    let tail: String = self.partial.chars().skip(count - TAIL_CHARS).collect();
                    Some(format!("🎙 …{tail}"))
                } else {
                    Some(format!("🎙 {}", self.partial))
                }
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
        // 采样通道有界：录音线程 5 ms 一块，256 块约 1.3 秒缓冲；
        // 状态机一拍没推进（解码忙）时录音侧丢块计数，不无界积压
        // 把内存与收尾延迟拖爆。
        let (sender, receiver) = mpsc::sync_channel(256);
        if let Err(error) = self.recorder.start(sender) {
            self.set_status(error);
            return false;
        }
        self.record_events = Some(receiver);
        self.recorder_stopped = false;
        self.finish_sent = false;
        self.partial.clear();
        self.heard_samples = false;
        self.voiced_samples = 0;
        self.status = None;
        self.transcriber.start(SAMPLE_RATE);
        self.phase = Phase::Recording { session };
        self.phase_since = Some(Instant::now());
        self.finish_timeout = FINISH_TIMEOUT;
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
        // 收尾超时按这一段实际录了多久算，赶在 phase_since 被覆盖前。
        self.finish_timeout = finish_timeout_for(
            self.phase_since
                .map(|since| since.elapsed())
                .unwrap_or_default(),
        );
        self.phase = Phase::Finishing { session };
        self.phase_since = Some(Instant::now());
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
        // 录音超时自动收尾：松开事件丢了也不能让麦克风一直开着。
        if matches!(self.phase, Phase::Recording { .. })
            && self
                .phase_since
                .is_some_and(|since| since.elapsed() >= MAX_RECORDING)
        {
            tracing::warn!(?session, "语音录音超过上限，自动收尾");
            self.recorder.stop();
            self.finish_timeout = finish_timeout_for(
                self.phase_since
                    .map(|since| since.elapsed())
                    .unwrap_or_default(),
            );
            self.phase = Phase::Finishing { session };
            self.phase_since = Some(Instant::now());
        }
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
                    // 静音幻听 / 纯标点不进浮窗：长按不说话时识别方
                    // 会自己冒出「./我/the」，显示出来像在乱识别。
                    if self.silent_hallucination(&text) {
                        continue;
                    }
                    let text = strip_trailing_period(&text).to_owned();
                    // 空 Partial 不覆盖已有文字：识别方会间歇报空，
                    // 浮窗在「请开始说话」与已识别文字间闪烁像消失了一样。
                    if text.is_empty() && !self.partial.is_empty() {
                        continue;
                    }
                    if text != self.partial {
                        tracing::debug!(chars = text.chars().count(), "语音 Partial");
                        self.partial = text;
                    }
                }
                // Final 录音中先到仍暂存、松开后交付；Error 录音中一到就
                // 立即交付：finish_with 停录音收尾，免得已失败的一段还
                // 开着麦克风、浮窗停在「请开始说话」误导用户继续说。
                terminal @ TranscriptEvent::Final(_)
                    if matches!(self.phase, Phase::Recording { .. }) =>
                {
                    self.pending_terminal = Some(terminal);
                    break;
                }
                terminal @ (TranscriptEvent::Final(_) | TranscriptEvent::Error(_)) => {
                    return Some(self.finish_with(session, terminal));
                }
            }
        }
        // 收尾超时作废（先取识别事件，已到的 Final 别因刚过线被丢）：识别方不给最终事件也不能把这一段挂死。
        if matches!(self.phase, Phase::Finishing { .. })
            && self
                .phase_since
                .is_some_and(|since| since.elapsed() >= self.finish_timeout)
        {
            // 录音尾巴可能还没交完（recorder_stopped 为假）就超时：
            // 停录音再作废，免得麦克风在作废后还开着。
            self.recorder.stop();
            self.transcriber.cancel();
            self.set_status("语音识别超时，这一段作废".to_owned());
            self.reset();
            return Some(VoiceOutcome::Failed { session });
        }
        None
    }

    /// 把录音通道里攒的采样都喂给识别方；录音出错就收尾这一段。
    fn drain_recorder(&mut self, session: SessionId) {
        let Some(receiver) = &self.record_events else {
            return;
        };
        // 一拍最多喂 512 块（约 2.5 秒音频）：通道积压再多也不
        // 把 Router 一拍拖成长尾，剩下的下一拍继续。
        let mut fed = 0usize;
        loop {
            fed += 1;
            if fed > 512 {
                return;
            }
            match receiver.try_recv() {
                Ok(RecordEvent::Samples(samples)) => {
                    if !samples.is_empty() {
                        self.heard_samples = true;
                        if chunk_has_voice(&samples) {
                            self.voiced_samples += samples.len();
                        }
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
        // 补 cancel：识别方那一段彻底收尾，迟到的 Partial / Final
        // 不再冒出来串到下一段，worker 缓冲也立刻释放。
        self.transcriber.cancel();
        match event {
            TranscriptEvent::Final(text) if self.silent_hallucination(&text) => {
                self.set_status("没听到声音".to_owned());
                self.reset();
                VoiceOutcome::Failed { session }
            }
            TranscriptEvent::Final(text) => {
                self.reset();
                VoiceOutcome::Final {
                    session,
                    text: strip_trailing_period(&text).to_owned(),
                }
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
        self.phase_since = None;
        self.finish_timeout = FINISH_TIMEOUT;
        self.record_events = None;
        self.recorder_stopped = false;
        self.finish_sent = false;
        self.partial.clear();
        self.heard_samples = false;
        self.voiced_samples = 0;
        self.pending_terminal = None;
    }
}

impl VoiceSession {
    /// 这段文本是不是静音幻听：纯标点 / 空白一律算；全程收到采样
    /// 却没有一记有声块时，任何文本都算（真说话 RMS 必过阈值）。
    fn silent_hallucination(&self, text: &str) -> bool {
        !text.chars().any(|c| c.is_alphanumeric())
            || (self.heard_samples && self.voiced_samples < MIN_VOICED_SAMPLES)
    }
}

/// 有声采样至少累计这么多（16 kHz 下约 100 ms）才算真说话：
/// 一记点击、咳嗽、关门声只有几毫秒，整段不该因此放行幻听。
const MIN_VOICED_SAMPLES: usize = 1600;

/// 一块采样（约 5 ms）算不算有声：RMS 过 0.01（约 -40 dBFS）。
/// 正常说话远高于此，静音 / 底噪低于此。
fn chunk_has_voice(samples: &[i16]) -> bool {
    if samples.is_empty() {
        return false;
    }
    let mean_square = samples
        .iter()
        .map(|s| {
            let v = f64::from(*s) / 32768.0;
            v * v
        })
        .sum::<f64>()
        / samples.len() as f64;
    mean_square > 0.0001
}

/// 语音文本去掉结尾一个句号「。」（识别方爱给整句加句号，上屏不要）：
/// 只动语音文本本身的最后一个字符，中间标点不管；组句前缀在 Router 那边
/// 另行拼接，不经过这里，前缀的句号不会被误删。Partial 显示与 Final 上屏共用。
fn strip_trailing_period(text: &str) -> &str {
    text.strip_suffix('。').unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::mpsc::SyncSender;

    use super::*;

    /// 假识别方：记调用，事件由测试预置；`finish` 后才放行 Final / Error。
    #[derive(Default)]
    struct FakeTranscriber {
        available: bool,
        started: usize,
        fed_samples: usize,
        finished: usize,
        cancelled: std::sync::Arc<std::sync::atomic::AtomicUsize>,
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
            self.cancelled
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.events.clear();
        }

        fn poll(&mut self) -> Option<TranscriptEvent> {
            self.events.pop_front()
        }
    }

    /// 假录音：`start` 记下通道，测试往里塞采样；`stop` 发 Stopped 并计数
    /// （计数走共享原子，装进 `VoiceSession` 后测试还能查停没停）。
    #[derive(Default)]
    struct FakeRecorder {
        sender: Option<SyncSender<RecordEvent>>,
        fail_start: Option<String>,
        stopped: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Recorder for FakeRecorder {
        fn start(&mut self, events: SyncSender<RecordEvent>) -> Result<(), String> {
            if let Some(error) = &self.fail_start {
                return Err(error.clone());
            }
            self.sender = Some(events);
            Ok(())
        }

        fn stop(&mut self) {
            self.stopped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
    fn key_up_and_cancel_stop_recorder_synchronously() {
        // 松键/取消必须当场停采集，不等 advance 推进或识别收尾：
        // 采集停止与解码解耦，麦克风指示不该等 Final。
        let recorder = FakeRecorder::default();
        let stopped = recorder.stopped.clone();
        let (mut voice, session) = session_with(available_transcriber(vec![]), recorder);
        assert!(voice.key_down(session));
        voice.key_up(session);
        assert_eq!(stopped.load(std::sync::atomic::Ordering::Relaxed), 1);

        let recorder = FakeRecorder::default();
        let stopped = recorder.stopped.clone();
        let (mut voice, session) = session_with(available_transcriber(vec![]), recorder);
        assert!(voice.key_down(session));
        voice.cancel();
        assert_eq!(stopped.load(std::sync::atomic::Ordering::Relaxed), 1);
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
    fn empty_partial_does_not_blank_the_prompt() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![
                TranscriptEvent::Partial("Yeah".to_owned()),
                TranscriptEvent::Partial(String::new()),
            ]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        assert_eq!(voice.advance(), None);
        assert_eq!(voice.prompt_text().as_deref(), Some("🎙 Yeah"));
        voice.cancel();
    }

    #[test]
    fn final_text_drops_one_trailing_period() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Final("你好呀。".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        voice.key_up(session);
        assert_eq!(
            voice.advance(),
            Some(VoiceOutcome::Final {
                session,
                text: "你好呀".to_owned(),
            })
        );
    }

    #[test]
    fn partial_prompt_drops_trailing_period_too() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Partial("你好呀。".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        assert_eq!(voice.advance(), None);
        assert_eq!(voice.prompt_text().as_deref(), Some("🎙 你好呀"));
        voice.cancel();
    }

    #[test]
    fn strip_trailing_period_only_touches_the_last_one() {
        assert_eq!(strip_trailing_period("你好呀。"), "你好呀");
        assert_eq!(strip_trailing_period("你好呀。。"), "你好呀。");
        assert_eq!(strip_trailing_period("先吃饭。再走"), "先吃饭。再走");
        assert_eq!(strip_trailing_period("你好呀"), "你好呀");
        assert_eq!(strip_trailing_period("。"), "");
        assert_eq!(strip_trailing_period(""), "");
    }

    #[test]
    fn recording_past_the_cap_finishes_by_itself() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Final("说完了".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        // 松开事件丢了：把阶段时刻拨到上限之前，下一拍自动收尾交付。
        let Some(past) = Instant::now().checked_sub(MAX_RECORDING + Duration::from_secs(1)) else {
            return; // 机器刚开机不久，单调时钟还拨不回去
        };
        voice.phase_since = Some(past);
        assert_eq!(
            voice.advance(),
            Some(VoiceOutcome::Final {
                session,
                text: "说完了".to_owned(),
            })
        );
        assert!(!voice.is_active());
    }

    #[test]
    fn finishing_past_the_timeout_fails_instead_of_hanging() {
        let (mut voice, session) =
            session_with(available_transcriber(vec![]), FakeRecorder::default());
        assert!(voice.key_down(session));
        voice.key_up(session);
        let Some(past) = Instant::now().checked_sub(FINISH_TIMEOUT + Duration::from_secs(1)) else {
            return;
        };
        voice.phase_since = Some(past);
        assert_eq!(voice.advance(), Some(VoiceOutcome::Failed { session }));
        assert!(!voice.is_active());
        assert!(voice.status().is_some_and(|s| s.contains("超时")));
        // 作废后能重新开始，不被挂死的一段堵住
        assert!(voice.key_down(session));
        voice.cancel();
    }

    #[test]
    fn silence_hallucination_filtered() {
        assert!(!chunk_has_voice(&[0; 80]));
        assert!(!chunk_has_voice(&[32; 80]));
        assert!(chunk_has_voice(&[1638; 80]));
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

    #[test]
    fn error_during_recording_fails_immediately_and_stops_recorder() {
        let recorder = FakeRecorder::default();
        let stopped = recorder.stopped.clone();
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Error("模型挂了".to_owned())]),
            recorder,
        );
        assert!(voice.key_down(session));
        // 还按着触发键没松开，Error 一到就交付失败并停录音，不暂存等松开。
        assert_eq!(voice.advance(), Some(VoiceOutcome::Failed { session }));
        assert!(!voice.is_active());
        assert_eq!(voice.status(), Some("模型挂了"));
        assert!(stopped.load(std::sync::atomic::Ordering::Relaxed) >= 1);
    }

    #[test]
    fn finish_with_cancels_transcriber() {
        let transcriber = available_transcriber(vec![TranscriptEvent::Final("好".to_owned())]);
        let cancelled = transcriber.cancelled.clone();
        let (mut voice, session) = session_with(transcriber, FakeRecorder::default());
        assert!(voice.key_down(session));
        voice.key_up(session);
        assert_eq!(
            voice.advance(),
            Some(VoiceOutcome::Final {
                session,
                text: "好".to_owned(),
            })
        );
        assert!(
            cancelled.load(std::sync::atomic::Ordering::Relaxed) >= 1,
            "Final 收尾必须 cancel 识别方，迟到事件不串段"
        );
    }

    #[test]
    fn finish_timeout_scales_with_recording_length() {
        assert_eq!(
            finish_timeout_for(Duration::from_secs(10)),
            Duration::from_secs(20)
        );
        assert_eq!(
            finish_timeout_for(Duration::from_secs(60)),
            Duration::from_secs(30)
        );
        assert_eq!(
            finish_timeout_for(Duration::from_secs(90)),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn long_recording_gets_longer_finish_timeout() {
        let (mut voice, session) =
            session_with(available_transcriber(vec![]), FakeRecorder::default());
        assert!(voice.key_down(session));
        // 假装录了 60 秒再松开：收尾超时应是 30 秒，不是固定 20 秒。
        let Some(recorded_since) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        voice.phase_since = Some(recorded_since);
        voice.key_up(session);
        // 松开后 21 秒还没结果：旧固定超时会作废，缩放后仍在等。
        let Some(finishing_since) = Instant::now().checked_sub(Duration::from_secs(21)) else {
            return;
        };
        voice.phase_since = Some(finishing_since);
        assert_eq!(voice.advance(), None);
        assert!(voice.is_active());
        // 过了缩放后的 30 秒仍没结果：作废收尾。
        let Some(finishing_since) = Instant::now().checked_sub(Duration::from_secs(31)) else {
            return;
        };
        voice.phase_since = Some(finishing_since);
        assert_eq!(voice.advance(), Some(VoiceOutcome::Failed { session }));
        assert!(!voice.is_active());
    }

    #[test]
    fn silent_recording_final_is_filtered_not_committed() {
        // 全程静音采样 + 识别方幻听「我」：Final 不上屏，交付 Failed。
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Final("我".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        voice.heard_samples = true;
        voice.voiced_samples = 0;
        voice.key_up(session);
        assert_eq!(voice.advance(), Some(VoiceOutcome::Failed { session }));
        assert!(voice.status().is_some_and(|s| s.contains("没听到")));
    }

    #[test]
    fn punctuation_only_final_is_filtered_even_with_voice() {
        let (mut voice, session) = session_with(
            available_transcriber(vec![TranscriptEvent::Final("。".to_owned())]),
            FakeRecorder::default(),
        );
        assert!(voice.key_down(session));
        voice.heard_samples = true;
        voice.voiced_samples = MIN_VOICED_SAMPLES;
        voice.key_up(session);
        assert_eq!(voice.advance(), Some(VoiceOutcome::Failed { session }));
    }

    #[test]
    fn chunk_has_voice_threshold_boundaries() {
        assert!(!chunk_has_voice(&[]));
        // RMS 恰在阈值 0.01（327.68）以下不算有声，以上算
        assert!(!chunk_has_voice(&[327; 80]));
        assert!(chunk_has_voice(&[328; 80]));
        assert!(chunk_has_voice(&[-1638; 80]));
    }

    /// 受控录音：按预置队列逐段喂采样（每段一串块 + 块间隔），
    /// `stop` 后发 `Stopped`。真麦克风换成可复现的采样源，
    /// 其余全走生产链路：`VoiceSession` 状态机 +
    /// `OfflineTranscriber` + worker + 真模型。
    type ControlledQueue =
        std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(Vec<Vec<i16>>, Duration)>>>;

    struct ControlledRecorder {
        queue: ControlledQueue,
        stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    }

    impl Recorder for ControlledRecorder {
        fn start(&mut self, events: SyncSender<RecordEvent>) -> Result<(), String> {
            let (chunks, interval) = self
                .queue
                .lock()
                .expect("controlled recorder queue")
                .pop_front()
                .expect("scenario queued before key_down");
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            self.stop = Some(stop.clone());
            std::thread::spawn(move || {
                for chunk in chunks {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    if events.send(RecordEvent::Samples(chunk)).is_err() {
                        return;
                    }
                    std::thread::sleep(interval);
                }
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = events.send(RecordEvent::Stopped);
            });
            Ok(())
        }

        fn stop(&mut self) {
            if let Some(stop) = &self.stop {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// B09/B06：实际 `VoiceSession` 受控录音端到端（真模型）。
    /// 环境同 worker 的 conformance 测试：
    /// `QINGYAN_MODEL_DOWNLOAD_DIR` + `QINGYAN_TEST_WAV`，
    /// model-download workflow 下载固定模型/音频后跑。
    /// 四段共用一个会话（识别器保活复用）：
    /// 1. 正常音量官方语音：录音中必须出 Partial 浮窗文字，
    ///    松开 Final 逐字等于 conformance 基线去尾句号
    ///    （参考文字「开放…」、官方输出「开饭…」，见 worker
    ///    测试说明；一致性≠准确率）；
    /// 2. 无样本：不喂任何采样，松开必须 Failed、不上屏；
    /// 3. 静音 + 一记 5 ms 短噪：浮窗只许「请开始说话」，
    ///    松开必须 Failed（静音幻听不进浮窗、不上屏）；
    /// 4. 低音量（整段 RMS 压到约 0.03，仍过有声门控）：
    ///    Final 必须非空上屏，文本只记录不钉死（低音量
    ///    准确率另评，不拿 conformance 基线硬套）。
    #[test]
    #[ignore = "需要 QINGYAN_MODEL_DOWNLOAD_DIR 与 QINGYAN_TEST_WAV（B09）"]
    fn real_voice_session_controlled_recording_end_to_end() {
        use qingjian_voice_offline::OfflineTranscriber;

        let dir = std::env::var_os("QINGYAN_MODEL_DOWNLOAD_DIR")
            .map(std::path::PathBuf::from)
            .expect("QINGYAN_MODEL_DOWNLOAD_DIR must point at the downloaded model dir");
        let wav = std::env::var_os("QINGYAN_TEST_WAV")
            .map(std::path::PathBuf::from)
            .expect("QINGYAN_TEST_WAV must point at the pinned official test wav");
        let speech = read_pcm16_mono_16k_wav_i16(&wav);
        assert!(speech.len() > SAMPLE_RATE as usize, "test wav too short");

        let queue = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let recorder = ControlledRecorder {
            queue: queue.clone(),
            stop: None,
        };
        let mut voice =
            VoiceSession::new(Box::new(OfflineTranscriber::new(dir)), Box::new(recorder));
        let session = SessionId(7);
        assert!(voice.available(), "downloaded model must be available");

        // 按下 -> 喂采样 hold 时长（期间收集浮窗文字）-> 松开
        // -> 等结果。返回 (录音中浮窗文字, 最终结果)。
        let mut run = |chunks: Vec<Vec<i16>>, interval: Duration, hold: Duration| {
            queue
                .lock()
                .expect("controlled recorder queue")
                .push_back((chunks, interval));
            assert!(voice.key_down(session), "key_down must start");
            let mut prompts = Vec::new();
            let started = Instant::now();
            while started.elapsed() < hold {
                assert_eq!(voice.advance(), None, "no outcome while holding");
                if let Some(prompt) = voice.prompt_text()
                    && prompts.last() != Some(&prompt)
                {
                    prompts.push(prompt);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            voice.key_up(session);
            let deadline = Instant::now() + Duration::from_secs(90);
            loop {
                if let Some(outcome) = voice.advance() {
                    assert!(!voice.is_active(), "session idle after outcome");
                    return (prompts, outcome);
                }
                assert!(Instant::now() < deadline, "outcome timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        // 1) 正常音量：10 ms 一块（160 采样，与生产录音回调
        // 同量级）、块间隔 10 ms 实时喂；浮窗必须出现过真
        // Partial。旧版 0.5 秒大块喂法测不出分块边界问题。
        let chunks: Vec<Vec<i16>> = speech.chunks(160).map(<[i16]>::to_vec).collect();
        let (prompts, outcome) = run(chunks, Duration::from_millis(10), Duration::from_secs(8));
        eprintln!("normal-volume prompts: {prompts:?}");
        assert!(
            prompts
                .iter()
                .any(|p| p.starts_with('🎙') && p != "🎙 请开始说话"),
            "partial must reach the prompt during recording: {prompts:?}"
        );
        assert_eq!(
            outcome,
            VoiceOutcome::Final {
                session,
                text: "开饭时间早上9点至下午5点".to_owned(),
            },
            "final must equal conformance baseline minus trailing period"
        );

        // 2) 无样本：一段采样都不喂。
        let (prompts, outcome) = run(
            Vec::new(),
            Duration::from_millis(10),
            Duration::from_secs(1),
        );
        eprintln!("no-samples prompts: {prompts:?}");
        assert_eq!(outcome, VoiceOutcome::Failed { session });

        // 3) 静音 + 短噪：1 秒静音里一记 5 ms 大声点击，
        // 有声累计不够 100 ms，浮窗不许出幻听字。
        let mut silence = vec![0i16; SAMPLE_RATE as usize];
        silence[..80].fill(16_384);
        let silence_chunks: Vec<Vec<i16>> = silence.chunks(160).map(<[i16]>::to_vec).collect();
        let (prompts, outcome) = run(
            silence_chunks,
            Duration::from_millis(10),
            Duration::from_millis(1500),
        );
        eprintln!("silence+click prompts: {prompts:?}");
        assert!(
            prompts.iter().all(|p| p == "🎙 请开始说话"),
            "silence must not put hallucinated text in the prompt: {prompts:?}"
        );
        assert_eq!(outcome, VoiceOutcome::Failed { session });

        // 4) 低音量：整段 RMS 压到约 0.03 再喂。
        let rms = (speech
            .iter()
            .map(|s| {
                let v = f64::from(*s) / 32768.0;
                v * v
            })
            .sum::<f64>()
            / speech.len() as f64)
            .sqrt();
        let factor = (0.03 / rms).min(1.0);
        eprintln!("low-volume: source rms={rms:.4} factor={factor:.3}");
        let quiet: Vec<i16> = speech
            .iter()
            .map(|s| (f64::from(*s) * factor) as i16)
            .collect();
        let chunks: Vec<Vec<i16>> = quiet.chunks(160).map(<[i16]>::to_vec).collect();
        let (prompts, outcome) = run(chunks, Duration::from_millis(10), Duration::from_secs(8));
        eprintln!("low-volume prompts: {prompts:?} outcome: {outcome:?}");
        match outcome {
            VoiceOutcome::Final { text, .. } => {
                assert!(
                    !text.trim().is_empty(),
                    "low-volume final must not be empty"
                );
            }
            other => panic!("low-volume speech must commit a final, got {other:?}"),
        }
    }

    /// 解析测试 WAV（PCM16 单声道 16 kHz，与 worker 测试同口径）。
    fn read_pcm16_mono_16k_wav_i16(path: &std::path::Path) -> Vec<i16> {
        let bytes = std::fs::read(path).expect("read test wav");
        assert_eq!(&bytes[0..4], b"RIFF", "test wav must be RIFF");
        assert_eq!(&bytes[8..12], b"WAVE", "test wav must be WAVE");
        let mut offset = 12;
        let mut samples = None;
        while offset + 8 <= bytes.len() {
            let chunk = &bytes[offset..offset + 4];
            let size = u32::from_le_bytes(
                bytes[offset + 4..offset + 8]
                    .try_into()
                    .expect("chunk size"),
            ) as usize;
            let body = &bytes[offset + 8..offset + 8 + size];
            match chunk {
                b"fmt " => {
                    let audio_format = u16::from_le_bytes(body[0..2].try_into().unwrap());
                    let channels = u16::from_le_bytes(body[2..4].try_into().unwrap());
                    let sample_rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
                    let bits = u16::from_le_bytes(body[14..16].try_into().unwrap());
                    assert_eq!(
                        (audio_format, channels, sample_rate, bits),
                        (1, 1, 16_000, 16),
                        "test wav must be PCM16 mono 16 kHz"
                    );
                }
                b"data" => {
                    samples = Some(
                        body.as_chunks::<2>()
                            .0
                            .iter()
                            .map(|pair| i16::from_le_bytes(*pair))
                            .collect::<Vec<i16>>(),
                    );
                }
                _ => {}
            }
            offset += 8 + size + (size % 2);
        }
        let samples = samples.expect("test wav must have a data chunk");
        assert!(!samples.is_empty(), "test wav must not be empty");
        samples
    }
}

// v15 safety candidate d0fd344 same-SHA model evidence trigger retry

// installer fix 624ade0 same-SHA three-evidence trigger

// installer fix same-SHA three-evidence trigger
// same-SHA evidence trigger: failed-notice candidate
