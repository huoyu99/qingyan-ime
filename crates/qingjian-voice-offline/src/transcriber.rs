//! SenseVoice 离线识别的 [`Transcriber`] 实现：后台线程常驻（[`super::worker`]），
//! 这边只往通道里放录音、取事件，接口不阻塞。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread;

use qingjian_core::{Transcriber, TranscriptEvent};

use super::OfflineVoiceConfig;
use super::error::OfflineVoiceError;
use super::worker::{self, Command, SessionEvent};

/// 命令通道上限：音频先在本侧合并（见 `audio_buffer`），
/// 通道里主要是控制命令，256 条足够；满时音频留缓冲重试，
/// 不无界积压、也不阻塞调用方（Router 线程）。
const COMMAND_CAPACITY: usize = 256;

/// 音频合并阈值（采样数，16 kHz 约 0.25 秒）：攒够才发一条
/// `Audio` 命令，worker 解码忙时命令数不随录音块数膨胀。
const AUDIO_FLUSH_SAMPLES: usize = 4_000;

/// 本侧音频缓冲上限（90 秒）：worker 长时间不收就丢最旧的，
/// 内存有界，日志计数。
const AUDIO_BUFFER_CAP: usize = 90 * 16_000;

pub struct OfflineTranscriber {
    config: OfflineVoiceConfig,
    /// 后台线程的命令通道；线程没开起来时为 `None`，`available()` 恒 false。
    commands: Option<SyncSender<Command>>,
    events: Receiver<SessionEvent>,
    /// 后台线程句柄：查死活，死了在下次 `start` 时重建。
    worker: Option<thread::JoinHandle<()>>,
    /// 还没发出去的音频（合并中 / 通道满重试中）。
    audio_buffer: Vec<i16>,
    /// `finish` 已请求但音频 / 命令还没发出去，`poll` 时重试。
    pending_finish: bool,
    /// 缓冲超限丢掉的采样数（日志计数）。
    dropped_samples: u64,
    /// 当前段的编号，事件只认这一段的，旧段迟到的事件丢弃。
    current: Option<u64>,
    next_session: u64,
    /// 线程开不起来等本地就能定的错误，先攒在这里等 `poll`。
    pending: VecDeque<TranscriptEvent>,
}

impl OfflineTranscriber {
    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self::with_config(OfflineVoiceConfig::new(model_dir))
    }

    pub fn with_config(config: OfflineVoiceConfig) -> Self {
        let mut transcriber = Self {
            config,
            commands: None,
            events: mpsc::channel().1,
            worker: None,
            audio_buffer: Vec::new(),
            pending_finish: false,
            dropped_samples: 0,
            current: None,
            next_session: 1,
            pending: VecDeque::new(),
        };
        transcriber.spawn_worker();
        transcriber
    }

    /// 开（或重开）后台线程：worker 死了（panic / 通道断）下次
    /// `start` 前调这里重建，不用重启 Server 才恢复语音。
    fn spawn_worker(&mut self) {
        let (command_sender, command_receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (event_sender, events) = mpsc::channel();
        let worker_config = self.config.clone();
        match thread::Builder::new()
            .name("qingjian-voice-offline".to_owned())
            .spawn(move || worker::run(worker_config, command_receiver, event_sender))
        {
            Ok(worker) => {
                self.commands = Some(command_sender);
                self.events = events;
                self.worker = Some(worker);
            }
            Err(error) => {
                tracing::error!(%error, "开不了离线语音识别线程");
                self.commands = None;
                self.worker = None;
            }
        }
    }

    /// worker 还活着：句柄没结束且命令通道还在。
    fn worker_alive(&self) -> bool {
        self.commands.is_some()
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
    }

    /// 发一条命令，不阻塞：通道满返回命令本身等重试，
    /// 通道断（worker 死了）记死、等下次 start 重建。
    fn try_send(&mut self, command: Command) -> Option<Command> {
        let Some(commands) = &self.commands else {
            return Some(command);
        };
        match commands.try_send(command) {
            Ok(()) => None,
            Err(TrySendError::Full(command)) => Some(command),
            Err(TrySendError::Disconnected(command)) => {
                tracing::warn!("离线语音 worker 通道已断，下次触发时重建");
                self.commands = None;
                Some(command)
            }
        }
    }

    /// 把合并的音频发出去；通道满就留缓冲（有界）下次重试。
    fn flush_audio(&mut self) {
        let Some(session) = self.current else {
            self.audio_buffer.clear();
            return;
        };
        if self.audio_buffer.is_empty() {
            return;
        }
        let samples = std::mem::take(&mut self.audio_buffer);
        if let Some(Command::Audio { samples, .. }) = self.try_send(Command::Audio {
            session,
            samples,
        }) {
            // 没发出去：放回缓冲头（期间可能又攒了新的，顺序别乱）。
            let mut restored = samples;
            restored.append(&mut self.audio_buffer);
            self.audio_buffer = restored;
            self.trim_audio_buffer();
        }
    }

    /// 音频全发出去后发 Finish；通道满就留 `pending_finish`
    /// 在 `poll` 里重试，不阻塞 Router、也不丢收尾。
    fn try_finish(&mut self) {
        if !self.pending_finish {
            return;
        }
        self.flush_audio();
        if !self.audio_buffer.is_empty() {
            return;
        }
        let Some(session) = self.current else {
            self.pending_finish = false;
            return;
        };
        if self.try_send(Command::Finish { session }).is_none() {
            self.pending_finish = false;
        }
    }

    fn trim_audio_buffer(&mut self) {
        if self.audio_buffer.len() > AUDIO_BUFFER_CAP {
            let excess = self.audio_buffer.len() - AUDIO_BUFFER_CAP;
            self.audio_buffer.drain(..excess);
            self.dropped_samples += excess as u64;
            tracing::warn!(
                dropped_samples = self.dropped_samples,
                "离线语音音频缓冲超限，丢最旧采样"
            );
        }
    }

    pub fn config(&self) -> &OfflineVoiceConfig {
        &self.config
    }

    /// 提前加载模型（冷加载数秒）。壳在语音入口亮起、或用户刚下完模型时调，
    /// 真正按下说话就不必等。模型不在时静默跳过，触发时再报。
    pub fn preload(&mut self) {
        self.send(Command::Preload);
    }

    /// 立刻释放模型占的内存（设置里关掉离线语音时调）。
    /// 正在识别的一段一并作废，之后不再有事件。
    pub fn release(&mut self) {
        self.current = None;
        self.pending.clear();
        self.audio_buffer.clear();
        self.pending_finish = false;
        self.send(Command::Release);
    }

    fn send(&mut self, command: Command) {
        // 控制命令（Preload / Release / Shutdown）发不出去就算了：
        // 通道满说明 worker 忙，下次触发 / 关闭时状态自然对齐。
        let _ = self.try_send(command);
    }
}

impl Transcriber for OfflineTranscriber {
    fn available(&self) -> bool {
        self.commands.is_some() && self.config.model_ready()
    }

    fn start(&mut self, sample_rate: u32) {
        // worker 死了就重建：一次 panic 不该让语音永久不可用。
        if !self.worker_alive() {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            self.spawn_worker();
        }
        let session = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        self.current = Some(session);
        self.pending.clear();
        self.audio_buffer.clear();
        self.pending_finish = false;
        if self.commands.is_none() {
            self.pending
                .push_back(TranscriptEvent::Error(OfflineVoiceError::Closed.describe()));
            return;
        }
        if self
            .try_send(Command::Start {
                session,
                sample_rate,
            })
            .is_some()
        {
            self.pending
                .push_back(TranscriptEvent::Error(OfflineVoiceError::Closed.describe()));
        }
    }

    fn feed(&mut self, samples: &[i16]) {
        if self.current.is_none() {
            return;
        }
        self.audio_buffer.extend_from_slice(samples);
        self.trim_audio_buffer();
        if self.audio_buffer.len() >= AUDIO_FLUSH_SAMPLES {
            self.flush_audio();
        }
    }

    fn finish(&mut self) {
        if self.current.is_some() {
            self.pending_finish = true;
            self.try_finish();
        }
    }

    fn cancel(&mut self) {
        if let Some(session) = self.current.take() {
            self.send(Command::Cancel { session });
        }
        self.pending.clear();
        self.audio_buffer.clear();
        self.pending_finish = false;
    }

    fn poll(&mut self) -> Option<TranscriptEvent> {
        self.try_finish();
        if let Some(event) = self.pending.pop_front() {
            if !matches!(event, TranscriptEvent::Partial(_)) {
                self.current = None;
            }
            return Some(event);
        }
        loop {
            match self.events.try_recv() {
                Ok(SessionEvent { session, event }) => {
                    // 旧段（已取消/已被新段顶掉）迟到的事件不要。
                    if self.current != Some(session) {
                        continue;
                    }
                    if !matches!(event, TranscriptEvent::Partial(_)) {
                        self.current = None;
                    }
                    return Some(event);
                }
                Err(TryRecvError::Empty) => return None,
                // 线程没交结果就走了（不该发生）：当出错收尾，壳好关面板。
                Err(TryRecvError::Disconnected) => {
                    // worker 死了：记死，下次 start 重建。
                    self.commands = None;
                    return self
                        .current
                        .take()
                        .map(|_| TranscriptEvent::Error(OfflineVoiceError::Closed.describe()));
                }
            }
        }
    }
}

impl Drop for OfflineTranscriber {
    fn drop(&mut self) {
        self.send(Command::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn missing_model_dir() -> PathBuf {
        // 指向一个不存在的目录，不依赖真模型文件，CI 上能跑。
        std::env::temp_dir().join("qingjian-voice-offline-no-such-model")
    }

    fn poll_until_error(transcriber: &mut OfflineTranscriber) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match transcriber.poll() {
                Some(TranscriptEvent::Error(message)) => return Some(message),
                Some(_) => {}
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
        None
    }

    #[test]
    fn unavailable_without_model() {
        let transcriber = OfflineTranscriber::new(missing_model_dir());
        assert!(!transcriber.available());
        assert!(!transcriber.config().model_ready());
    }

    #[test]
    fn start_without_model_reports_error_not_panic() {
        let mut transcriber = OfflineTranscriber::new(missing_model_dir());
        transcriber.start(16_000);
        transcriber.feed(&[0; 1600]);
        transcriber.finish();
        let message = poll_until_error(&mut transcriber).expect("应收到 Error 事件");
        assert!(message.contains("还没下载"), "实际文案：{message}");
        // 出错后这一段结束，不再有事件。
        assert!(transcriber.poll().is_none());
    }

    #[test]
    fn cancel_without_model_stays_silent() {
        let mut transcriber = OfflineTranscriber::new(missing_model_dir());
        transcriber.start(16_000);
        transcriber.cancel();
        thread::sleep(Duration::from_millis(100));
        assert!(transcriber.poll().is_none());
    }

    #[test]
    fn config_defaults() {
        let config = OfflineVoiceConfig::new("models/sensevoice");
        assert_eq!(config.language, "auto");
        assert!(config.use_itn);
        assert_eq!(
            config.model_path(),
            PathBuf::from("models/sensevoice/model.int8.onnx")
        );
        assert_eq!(
            config.tokens_path(),
            PathBuf::from("models/sensevoice/tokens.txt")
        );
    }
}
