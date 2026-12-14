//! SenseVoice 离线识别的 [`Transcriber`] 实现：后台线程常驻（[`super::worker`]），
//! 这边只往通道里放录音、取事件，接口不阻塞。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

use qingjian_core::{Transcriber, TranscriptEvent};

use super::OfflineVoiceConfig;
use super::error::OfflineVoiceError;
use super::worker::{self, Command, SessionEvent};

pub struct OfflineTranscriber {
    config: OfflineVoiceConfig,
    /// 后台线程的命令通道；线程没开起来时为 `None`，`available()` 恒 false。
    commands: Option<Sender<Command>>,
    events: Receiver<SessionEvent>,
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
        let (command_sender, command_receiver) = mpsc::channel();
        let (event_sender, events) = mpsc::channel();
        let worker_config = config.clone();
        let spawned = thread::Builder::new()
            .name("qingjian-voice-offline".to_owned())
            .spawn(move || worker::run(worker_config, command_receiver, event_sender));
        let commands = match spawned {
            Ok(_) => Some(command_sender),
            Err(error) => {
                tracing::error!(%error, "开不了离线语音识别线程");
                None
            }
        };
        Self {
            config,
            commands,
            events,
            current: None,
            next_session: 1,
            pending: VecDeque::new(),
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
        self.send(Command::Release);
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }
}

impl Transcriber for OfflineTranscriber {
    fn available(&self) -> bool {
        self.commands.is_some() && self.config.model_ready()
    }

    fn start(&mut self, sample_rate: u32) {
        let session = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        self.current = Some(session);
        self.pending.clear();
        if self.commands.is_none() {
            self.pending
                .push_back(TranscriptEvent::Error(OfflineVoiceError::Closed.describe()));
            return;
        }
        self.send(Command::Start {
            session,
            sample_rate,
        });
    }

    fn feed(&mut self, samples: &[i16]) {
        if let Some(session) = self.current {
            self.send(Command::Audio {
                session,
                samples: samples.to_vec(),
            });
        }
    }

    fn finish(&mut self) {
        if let Some(session) = self.current {
            self.send(Command::Finish { session });
        }
    }

    fn cancel(&mut self) {
        if let Some(session) = self.current.take() {
            self.send(Command::Cancel { session });
        }
        self.pending.clear();
    }

    fn poll(&mut self) -> Option<TranscriptEvent> {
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
