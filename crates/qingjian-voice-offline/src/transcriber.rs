//! SenseVoice 离线识别的 [`Transcriber`] 实现：后台线程常驻（[`super::worker`]），
//! 这边只往通道里放录音、取事件，接口不阻塞。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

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

/// worker 重建失败后的退避：`recover_if_idle` 在每条消息 / 每拍
/// tick 都可能被调，spawn 持续失败时不能高频重试拖住 Router。
const SPAWN_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// idle recover 的纯判定：活着不用动；死了但线程还没结束
/// （通道断了、解码挂着）绝不 join 等它、也不再 spawn 一条
/// 并行 worker 抢模型内存，等它真结束后的下一拍再重建；
/// 上次 spawn 失败未过退避期也不重试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoverDecision {
    Alive,
    WaitForExit,
    Backoff,
    Respawn,
}

fn recover_decision(
    alive: bool,
    worker_finished: bool,
    since_spawn_failure: Option<Duration>,
) -> RecoverDecision {
    if alive {
        return RecoverDecision::Alive;
    }
    if !worker_finished {
        return RecoverDecision::WaitForExit;
    }
    if since_spawn_failure.is_some_and(|age| age < SPAWN_RETRY_BACKOFF) {
        return RecoverDecision::Backoff;
    }
    RecoverDecision::Respawn
}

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
    /// 还没发出去的控制命令（Start / Cancel / Release / Preload），按序重试。
    /// 通道满时控制命令不许丢：Cancel 丢了旧段会在 worker 里继续解码、
    /// Release 丢了模型内存不放、Start 丢了这一段直接废掉。合并规则见
    /// `queue_control`，队列因此恒为个位数，不无界积压。
    pending_control: VecDeque<Command>,
    /// 当前段的 `Start` 已真正发到 worker；没发出去前音频只攒不发，
    /// 免得 Audio 抢在 Start 前面被 worker 当无主音频丢掉。
    started: bool,
    /// 缓冲超限丢掉的采样数（日志计数）。
    dropped_samples: u64,
    /// 当前段的编号，事件只认这一段的，旧段迟到的事件丢弃。
    current: Option<u64>,
    next_session: u64,
    /// 线程开不起来等本地就能定的错误，先攒在这里等 `poll`。
    pending: VecDeque<TranscriptEvent>,
    /// 上次 spawn 失败时刻：退避期内 recover 不重试（见
    /// [`SPAWN_RETRY_BACKOFF`]）。
    last_spawn_failure: Option<Instant>,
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
            pending_control: VecDeque::new(),
            started: false,
            dropped_samples: 0,
            current: None,
            next_session: 1,
            pending: VecDeque::new(),
            last_spawn_failure: None,
        };
        transcriber.spawn_worker();
        transcriber
    }

    /// 开（或重开）后台线程：worker 死了（panic / 通道断）下次
    /// `start` 前调这里重建，不用重启 Server 才恢复语音。
    fn spawn_worker(&mut self) {
        // 新 worker 是干净的：旧队列里的 Cancel / Release 对它没有意义
        // （没会话、没加载模型），清掉免得误杀新段；Start 由调用方重新排。
        self.pending_control.clear();
        self.started = false;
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
                self.last_spawn_failure = None;
            }
            Err(error) => {
                tracing::error!(%error, "开不了离线语音识别线程");
                self.commands = None;
                self.worker = None;
                self.last_spawn_failure = Some(Instant::now());
            }
        }
    }

    /// worker 还活着吗：通道在、线程没结束。FFI 层崩溃 / 线程
    /// panic 都会让它变假，`available` 与各入口据此重建，
    /// 不等用户按了触发键才发现语音已死。
    fn worker_alive(&self) -> bool {
        self.commands.is_some()
            && !self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
    }

    /// worker 死了就重建：`start` / `preload` / idle recover 共用，
    /// 一次崩溃不该让语音永久不可用、也不用重启 Server。
    /// 线程还没结束（通道断了但解码挂着）时绝不 join——join 会把
    /// Router 线程无限期堵在挂死的解码上；也不并行 spawn 第二条
    /// worker 抢模型内存。这一拍先报不可用，等它真结束后的下一拍
    /// recover 再重建。spawn 失败有退避，不高频重试。
    fn ensure_worker(&mut self) {
        let worker_finished = self
            .worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished());
        match recover_decision(
            self.worker_alive(),
            worker_finished,
            self.last_spawn_failure.map(|at| at.elapsed()),
        ) {
            RecoverDecision::Alive | RecoverDecision::WaitForExit | RecoverDecision::Backoff => {}
            RecoverDecision::Respawn => {
                if let Some(worker) = self.worker.take() {
                    // 已确认结束，join 只是回收，不会等。
                    let _ = worker.join();
                }
                tracing::warn!("离线语音 worker 已死，重建");
                self.spawn_worker();
            }
        }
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

    /// 控制命令入队并尽量立刻发；通道满就留队，在后续
    /// `poll` / `feed` / `finish` / `start` 时按原序重试，绝不丢弃。
    ///
    /// 合并规则（保证队列有界、且不改变最终状态）：
    /// - `Release` 顶掉排队的 `Preload` / `Cancel` / `Start` / 旧 `Release`：
    ///   释放后这些都没意义；但已发出的命令不受影响，顺序仍由通道保证，
    ///   `Release` 之后排的 `Start`（关掉又重开）照常在其后发出，不会被误杀。
    /// - `Cancel` 顶掉同段排队的 `Start`（还没开始就取消，worker 不必知道
    ///   这一段；但 Cancel 本身仍发：Start 可能已在通道里，靠 session 号对齐）；
    ///   已有 `Release` 排队时 Cancel 多余，不入队。
    /// - 新 `Start` 顶掉排队的旧 `Start`（旧段已被新段取代，与 trait 约定一致）。
    /// - `Preload` 只留一条；已有 `Release` 排队时不入队（刚释放又预加载是浪费，
    ///   真要再用下次 `Start` 会加载）。
    fn queue_control(&mut self, command: Command) {
        match &command {
            Command::Release => {
                self.pending_control.retain(|queued| {
                    !matches!(
                        queued,
                        Command::Preload
                            | Command::Cancel { .. }
                            | Command::Start { .. }
                            | Command::Release
                    )
                });
            }
            Command::Cancel { session } => {
                if self
                    .pending_control
                    .iter()
                    .any(|queued| matches!(queued, Command::Release))
                {
                    return;
                }
                self.pending_control.retain(|queued| {
                    !matches!(
                        queued,
                        Command::Start { session: queued_session, .. }
                        | Command::Cancel { session: queued_session }
                            if queued_session == session
                    )
                });
            }
            Command::Start { .. } => {
                self.pending_control
                    .retain(|queued| !matches!(queued, Command::Start { .. }));
            }
            Command::Preload => {
                if self
                    .pending_control
                    .iter()
                    .any(|queued| matches!(queued, Command::Preload | Command::Release))
                {
                    return;
                }
            }
            Command::Audio { .. } | Command::Finish { .. } | Command::Shutdown => {
                unreachable!("音频 / Finish / Shutdown 不走控制队列")
            }
        }
        self.pending_control.push_back(command);
        self.flush_control();
    }

    /// 把排队的控制命令按序尽量发出去；通道满就停在队首等下次重试，
    /// 后面的命令不许超车（尤其 `Start` 不许抢到 `Release` 前面）。
    fn flush_control(&mut self) {
        while let Some(command) = self.pending_control.pop_front() {
            let started_session = match &command {
                Command::Start { session, .. } => Some(*session),
                _ => None,
            };
            match self.try_send(command) {
                None => {
                    if started_session.is_some() && started_session == self.current {
                        self.started = true;
                    }
                }
                Some(command) => {
                    self.pending_control.push_front(command);
                    break;
                }
            }
        }
    }

    /// 把合并的音频发出去；通道满就留缓冲（有界）下次重试。
    /// `Start` 还没发出去时只攒不发（见 `started`）。
    fn flush_audio(&mut self) {
        if !self.started {
            return;
        }
        let Some(session) = self.current else {
            self.audio_buffer.clear();
            return;
        };
        if self.audio_buffer.is_empty() {
            return;
        }
        let samples = std::mem::take(&mut self.audio_buffer);
        if let Some(Command::Audio { samples, .. }) =
            self.try_send(Command::Audio { session, samples })
        {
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
        if !self.pending_finish || !self.started {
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
        // 预加载也是健康恢复点：worker 死了先重建再预加载，
        // 免得设置页亮起语音入口时还对着死线程排队。
        self.ensure_worker();
        self.queue_control(Command::Preload);
    }

    /// 立刻释放模型占的内存（设置里关掉离线语音时调）。
    /// 正在识别的一段一并作废，之后不再有事件。
    pub fn release(&mut self) {
        self.current = None;
        self.started = false;
        self.pending.clear();
        self.audio_buffer.clear();
        self.pending_finish = false;
        // 不丢：通道满时排队重试，worker 解码再忙也会在排空后收到；
        // 本侧 current 已清，旧段迟到的事件按 session 号过滤，不串段。
        self.queue_control(Command::Release);
    }
}

impl Transcriber for OfflineTranscriber {
    fn recover(&mut self) {
        if self.current.is_none() {
            self.ensure_worker();
        }
    }

    fn available(&self) -> bool {
        // 线程已结束（崩溃）时报不可用：门控不接管触发，
        // 下次 start / preload 重建后恢复，不假装可用开一段哑录音。
        self.worker_alive() && self.config.model_ready()
    }

    fn start(&mut self, sample_rate: u32) {
        // worker 死了就重建：一次 panic 不该让语音永久不可用。
        self.ensure_worker();
        let session = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        self.current = Some(session);
        self.started = false;
        self.pending.clear();
        self.audio_buffer.clear();
        self.pending_finish = false;
        if self.commands.is_none() {
            self.pending
                .push_back(TranscriptEvent::Error(OfflineVoiceError::Closed.describe()));
            return;
        }
        // 通道满不报错、不丢：排队重试（`poll` / `feed` 时发），
        // 音频先攒在本侧缓冲，Start 发出去后才跟上。
        self.queue_control(Command::Start {
            session,
            sample_rate,
        });
    }

    fn feed(&mut self, samples: &[i16]) {
        self.flush_control();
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
        self.flush_control();
        if self.current.is_some() {
            self.pending_finish = true;
            self.try_finish();
        }
    }

    fn cancel(&mut self) {
        if let Some(session) = self.current.take() {
            // 不丢：通道满时排队重试。worker 还在解码旧段时 Cancel 只能
            // 等它排空通道才生效（线程杀不掉），但本侧已清 current，
            // 旧段事件按 session 号过滤，新段 Start 排在 Cancel 之后，
            // 不会串段。
            self.queue_control(Command::Cancel { session });
        }
        self.started = false;
        self.pending.clear();
        self.audio_buffer.clear();
        self.pending_finish = false;
    }

    fn poll(&mut self) -> Option<TranscriptEvent> {
        self.flush_control();
        // Start 刚排队发出去时，把 feed 期间攒够的音频跟上；
        // 没攒够的继续合并，不因 poll 频繁就切碎音频命令。
        if self.audio_buffer.len() >= AUDIO_FLUSH_SAMPLES {
            self.flush_audio();
        }
        self.try_finish();
        if let Some(event) = self.pending.pop_front() {
            if !matches!(event, TranscriptEvent::Partial(_)) {
                self.current = None;
            }
            return Some(event);
        }
        // worker 线程已结束但事件通道还没断开信号时，先收尾本段
        // 报 Error，不让状态机等到收尾超时才发现识别已死。
        if !self.worker_alive() && self.current.is_some() {
            self.commands = None;
            self.started = false;
            return self
                .current
                .take()
                .map(|_| TranscriptEvent::Error(OfflineVoiceError::Closed.describe()));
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
                    // worker 死了：记死，下次 start 重建（重建时清控制队列）。
                    self.commands = None;
                    self.started = false;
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
        // Shutdown 发不出去也无妨：本结构体销毁时命令通道的发送端随之关闭，
        // worker 排空通道后收到 Disconnected 同样退出。排队的 Cancel /
        // Release 也在通道排空时先被处理，不会因为 Shutdown 丢了而漏掉。
        let _ = self.try_send(Command::Shutdown);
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

    /// 假通道转写器：容量可控、不开真 worker，专测控制队列。
    fn fake_transcriber(capacity: usize) -> (OfflineTranscriber, Receiver<Command>) {
        let (commands, receiver) = mpsc::sync_channel(capacity);
        let transcriber = OfflineTranscriber {
            config: OfflineVoiceConfig::new(missing_model_dir()),
            commands: Some(commands),
            // 事件发送端留活：掉了的话 poll 会误判 worker 已死、清掉命令通道。
            events: {
                let (sender, receiver) = mpsc::channel();
                std::mem::forget(sender);
                receiver
            },
            worker: None,
            audio_buffer: Vec::new(),
            pending_finish: false,
            pending_control: VecDeque::new(),
            started: false,
            dropped_samples: 0,
            current: None,
            next_session: 1,
            pending: VecDeque::new(),
            last_spawn_failure: None,
        };
        (transcriber, receiver)
    }

    #[test]
    fn cancel_is_not_dropped_when_channel_full() {
        // 容量 1：Start 占满通道，Cancel 发不出去必须排队，
        // 通道腾出后 poll 重试发出，session 号对齐。
        let (mut transcriber, receiver) = fake_transcriber(1);
        transcriber.start(16_000);
        transcriber.cancel();
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Start { session: 1, .. })
        ));
        assert!(receiver.try_recv().is_err(), "Cancel 还在排队");
        assert!(transcriber.poll().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Cancel { session: 1 })
        ));
    }

    #[test]
    fn release_supersedes_queued_cancel_and_is_not_dropped() {
        let (mut transcriber, receiver) = fake_transcriber(1);
        transcriber.preload();
        transcriber.current = Some(7);
        transcriber.cancel();
        transcriber.release();
        assert!(matches!(receiver.try_recv(), Ok(Command::Preload)));
        assert!(transcriber.poll().is_none());
        assert!(matches!(receiver.try_recv(), Ok(Command::Release)));
        assert!(receiver.try_recv().is_err(), "被顶掉的 Cancel 不该再发");
    }

    #[test]
    fn start_queued_behind_release_keeps_order() {
        // 关掉又立刻重开：Start 不许抢到 Release 前面被误杀。
        let (mut transcriber, receiver) = fake_transcriber(1);
        transcriber.preload();
        transcriber.release();
        transcriber.start(16_000);
        assert!(matches!(receiver.try_recv(), Ok(Command::Preload)));
        assert!(transcriber.poll().is_none());
        assert!(matches!(receiver.try_recv(), Ok(Command::Release)));
        assert!(transcriber.poll().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Start { session: 1, .. })
        ));
    }

    #[test]
    fn start_is_not_dropped_and_audio_waits_for_it() {
        // 通道满时 Start 排队不报错；feed 的音频先攒着，
        // Start 发出去后音频才跟上，顺序不乱。
        let (mut transcriber, receiver) = fake_transcriber(1);
        transcriber.preload();
        transcriber.start(16_000);
        transcriber.feed(&[0; AUDIO_FLUSH_SAMPLES]);
        assert!(transcriber.pending.is_empty(), "Start 排队不该报 Error");
        assert!(matches!(receiver.try_recv(), Ok(Command::Preload)));
        assert!(transcriber.poll().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Start { session: 1, .. })
        ));
        assert!(transcriber.poll().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Audio { session: 1, samples }) if samples.len() == AUDIO_FLUSH_SAMPLES
        ));
    }

    #[test]
    fn cancel_drops_queued_start() {
        // 还没发出去就取消：Start 不必再发，Cancel 仍发（对齐 session）。
        let (mut transcriber, receiver) = fake_transcriber(1);
        transcriber.preload();
        transcriber.start(16_000);
        transcriber.cancel();
        assert!(matches!(receiver.try_recv(), Ok(Command::Preload)));
        assert!(transcriber.poll().is_none());
        assert!(matches!(
            receiver.try_recv(),
            Ok(Command::Cancel { session: 1 })
        ));
        assert!(receiver.try_recv().is_err(), "被顶掉的 Start 不该再发");
    }

    #[test]
    fn preload_coalesces_to_one() {
        let (mut transcriber, receiver) = fake_transcriber(1);
        transcriber.preload();
        transcriber.preload();
        transcriber.preload();
        assert!(matches!(receiver.try_recv(), Ok(Command::Preload)));
        assert!(transcriber.poll().is_none());
        assert!(matches!(receiver.try_recv(), Ok(Command::Preload)));
        assert!(transcriber.poll().is_none());
        assert!(receiver.try_recv().is_err(), "第三条 Preload 应被合并掉");
    }

    #[test]
    fn dead_worker_reports_unavailable_and_recover_respawns() {
        // 模拟 worker 崩溃：线程结束、通道还在。available 必须
        // 报假（门控不接管），preload 必须重建出活线程。
        let mut transcriber = OfflineTranscriber::new(missing_model_dir());
        assert!(transcriber.worker_alive());
        // 杀掉 worker：发 Shutdown 并等它退出，通道故意留着。
        let _ = transcriber.try_send(Command::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(5);
        while transcriber.worker_alive() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!transcriber.worker_alive(), "worker 应已退出");
        assert!(!transcriber.available());
        transcriber.recover();
        assert!(transcriber.worker_alive(), "recover 应重建 worker");
    }

    #[test]
    fn recover_never_joins_unfinished_worker_and_backs_off_spawn_failure() {
        // 活着：不动。
        assert_eq!(recover_decision(true, false, None), RecoverDecision::Alive);
        // 通道断了但线程没结束（解码挂着）：不 join、不并行 spawn。
        assert_eq!(
            recover_decision(false, false, None),
            RecoverDecision::WaitForExit
        );
        // 线程已结束且没失败过：重建。
        assert_eq!(
            recover_decision(false, true, None),
            RecoverDecision::Respawn
        );
        // spawn 刚失败：退避期内不重试，过了退避才重试。
        assert_eq!(
            recover_decision(false, true, Some(Duration::from_secs(1))),
            RecoverDecision::Backoff
        );
        assert_eq!(
            recover_decision(false, true, Some(SPAWN_RETRY_BACKOFF)),
            RecoverDecision::Respawn
        );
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
