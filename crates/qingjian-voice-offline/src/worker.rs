//! 后台识别线程：独占 sherpa-onnx 识别器，这边只往通道里放录音、取事件。
//!
//! 线程常驻而非一段一开：识别器懒加载（首次 `Start` 或 `Preload` 才加载，
//! 冷加载数秒），之后保活复用，空闲超过配置时长释放。
//! 中间结果靠定时对已收缓冲重解码模拟流式（SenseVoice 是整段识别、没有真 partial，
//! 官方模拟流式示例同理，只是它另用 Silero VAD 切段；本 crate 不引第二个模型，
//! 长句靠整段重解码，超过 [`MAX_PARTIAL_SECONDS`] 就只等最终结果，免得 CPU 被吃满）。

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig};

use crate::OfflineVoiceConfig;
use crate::error::OfflineVoiceError;

/// 一段录音最长收多少秒，超出的音频直接丢弃（防按住不放把内存和解码拖爆）。
const MAX_SECONDS: usize = 90;

/// 缓冲超过这个时长就不再出中间结果，只在 `Finish` 时整段解码一次。
const MAX_PARTIAL_SECONDS: usize = 30;

/// 线程醒来查中间结果与空闲释放的间隔。
const TICK: Duration = Duration::from_millis(50);

pub enum Command {
    /// 开始新的一段；上一段没收尾的直接作废（与 trait 约定一致）。
    Start {
        session: u64,
        sample_rate: u32,
    },
    Audio {
        session: u64,
        samples: Vec<i16>,
    },
    Finish {
        session: u64,
    },
    Cancel {
        session: u64,
    },
    /// 提前加载识别器（壳在语音入口亮起时调，免得按下才等冷加载）。
    Preload,
    /// 立刻释放识别器（设置里关掉离线语音时调）。
    Release,
    Shutdown,
}

pub struct SessionEvent {
    pub session: u64,
    pub event: TranscriptEvent,
}

struct Session {
    id: u64,
    sample_rate: u32,
    /// 已收音频，f32 单声道（喂进来时从 i16 转好）。
    samples: Vec<f32>,
    last_partial_at: Instant,
    last_partial_len: usize,
    last_partial_text: String,
}

pub fn run(config: OfflineVoiceConfig, commands: Receiver<Command>, events: Sender<SessionEvent>) {
    let mut recognizer: Option<OfflineRecognizer> = None;
    let mut session: Option<Session> = None;
    let mut last_used = Instant::now();

    loop {
        match commands.recv_timeout(TICK) {
            Ok(Command::Start {
                session: id,
                sample_rate,
            }) => {
                session = None;
                match ensure_recognizer(&config, &mut recognizer) {
                    Ok(()) => {
                        last_used = Instant::now();
                        session = Some(Session {
                            id,
                            sample_rate,
                            samples: Vec::new(),
                            last_partial_at: Instant::now(),
                            last_partial_len: 0,
                            last_partial_text: String::new(),
                        });
                    }
                    Err(error) => {
                        tracing::error!(%error, "离线语音模型加载失败");
                        let _ = events.send(SessionEvent {
                            session: id,
                            event: TranscriptEvent::Error(error.describe()),
                        });
                    }
                }
            }
            Ok(Command::Audio {
                session: id,
                samples,
            }) => {
                if let Some(current) = session.as_mut().filter(|s| s.id == id) {
                    let cap = MAX_SECONDS * current.sample_rate.max(1) as usize;
                    let room = cap.saturating_sub(current.samples.len());
                    current
                        .samples
                        .extend(samples.iter().take(room).map(|&s| s as f32 / 32768.0));
                }
            }
            Ok(Command::Finish { session: id }) => {
                if session.as_ref().is_some_and(|s| s.id == id) {
                    let current = session.take().expect("刚确认过当前段存在");
                    last_used = Instant::now();
                    let event = match recognizer.as_ref() {
                        Some(recognizer) => decode_final(recognizer, &current),
                        // Start 时加载成功才会建 session，走到这里识别器必在；
                        // 真不在就按加载失败收尾，不 panic。
                        None => {
                            TranscriptEvent::Error(OfflineVoiceError::ModelLoadFailed.describe())
                        }
                    };
                    let _ = events.send(SessionEvent { session: id, event });
                }
            }
            Ok(Command::Cancel { session: id }) => {
                if session.as_ref().is_some_and(|s| s.id == id) {
                    session = None;
                    last_used = Instant::now();
                }
            }
            Ok(Command::Preload) => {
                if let Err(error) = ensure_recognizer(&config, &mut recognizer) {
                    // 预加载失败不打扰用户，真正触发时 Start 还会再报一次。
                    tracing::warn!(%error, "离线语音模型预加载失败");
                } else {
                    last_used = Instant::now();
                }
            }
            Ok(Command::Release) => {
                session = None;
                recognizer = None;
            }
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }

        // 说话途中的中间结果：到间隔、缓冲有新增、时长没超限才重解码。
        if let (Some(recognizer), Some(current)) = (recognizer.as_ref(), session.as_mut()) {
            let rate = current.sample_rate.max(1) as usize;
            let grew = current.samples.len() > current.last_partial_len;
            let long_enough = current.samples.len() >= rate / 2;
            let not_too_long = current.samples.len() <= MAX_PARTIAL_SECONDS * rate;
            if grew
                && long_enough
                && not_too_long
                && current.last_partial_at.elapsed() >= config.partial_interval
            {
                current.last_partial_at = Instant::now();
                current.last_partial_len = current.samples.len();
                if let Some(text) = decode(recognizer, current.sample_rate, &current.samples)
                    && !text.is_empty()
                    && text != current.last_partial_text
                {
                    current.last_partial_text = text.clone();
                    let _ = events.send(SessionEvent {
                        session: current.id,
                        event: TranscriptEvent::Partial(text),
                    });
                }
            }
        }

        // 空闲释放：没在识别、识别器已加载、闲够久了就放掉，内存还给系统。
        if session.is_none()
            && recognizer.is_some()
            && config
                .idle_release
                .is_some_and(|idle| last_used.elapsed() >= idle)
        {
            recognizer = None;
            tracing::debug!("离线语音识别器空闲释放");
        }
    }
}

/// 识别器不在就加载。先查文件再建，`create()` 失败无详情，文件齐全性是唯一能先排的因。
fn ensure_recognizer(
    config: &OfflineVoiceConfig,
    recognizer: &mut Option<OfflineRecognizer>,
) -> Result<(), OfflineVoiceError> {
    if recognizer.is_some() {
        return Ok(());
    }
    if !config.model_ready() {
        return Err(OfflineVoiceError::ModelMissing);
    }
    let model = config
        .model_path()
        .to_str()
        .ok_or(OfflineVoiceError::ModelPathNotUtf8)?
        .to_owned();
    let tokens = config
        .tokens_path()
        .to_str()
        .ok_or(OfflineVoiceError::ModelPathNotUtf8)?
        .to_owned();

    // 配置结构体 Default 全零，相关字段逐个显式赋值（官方示例同款写法）：
    // sense_voice 三件套 + tokens + 线程数 + debug，漏填不报错只行为异常。
    let mut recognizer_config = OfflineRecognizerConfig::default();
    recognizer_config.model_config.sense_voice.model = Some(model);
    recognizer_config.model_config.sense_voice.language = Some(config.language.clone());
    recognizer_config.model_config.sense_voice.use_itn = config.use_itn;
    recognizer_config.model_config.tokens = Some(tokens);
    recognizer_config.model_config.num_threads = config.num_threads.max(1);
    recognizer_config.model_config.debug = false;
    recognizer_config.decoding_method = Some("greedy_search".to_owned());

    let started = Instant::now();
    *recognizer = Some(
        OfflineRecognizer::create(&recognizer_config).ok_or(OfflineVoiceError::ModelLoadFailed)?,
    );
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "离线语音模型加载完成"
    );
    Ok(())
}

fn decode_final(recognizer: &OfflineRecognizer, session: &Session) -> TranscriptEvent {
    // 不足 0.2 秒的录音多半是误触，不送识别。
    if session.samples.len() < session.sample_rate.max(1) as usize / 5 {
        return TranscriptEvent::Error(OfflineVoiceError::NoSpeech.describe());
    }
    match decode(recognizer, session.sample_rate, &session.samples) {
        Some(text) if !text.trim().is_empty() => TranscriptEvent::Final(text),
        _ => TranscriptEvent::Error(OfflineVoiceError::NoSpeech.describe()),
    }
}

fn decode(recognizer: &OfflineRecognizer, sample_rate: u32, samples: &[f32]) -> Option<String> {
    let stream = recognizer.create_stream();
    stream.accept_waveform(sample_rate as i32, samples);
    recognizer.decode(&stream);
    stream.get_result().map(|result| result.text)
}
