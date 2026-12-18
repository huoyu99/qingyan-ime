//! WASAPI 录音线程：默认麦克风，共享模式。
//!
//! 先试自动转换（autoconvert）直接拿 16 kHz 单声道 f32，系统音频引擎做重采样与
//! 声道混合；个别驱动拒绝自动转换时退回设备 mix format 自己混声道 + 重采样
//! （[`super::recorder`] 的纯函数）。轮询模式读缓冲，`stop` 置标志，线程把尾巴
//! 读完交回再发 `Stopped`。COM 在录音线程里初始化，WASAPI 对象不出线程。

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use super::recorder::{RecordEvent, Recorder, SAMPLE_RATE, downmix_to_mono_i16, resample_to_16k};

/// 轮询间隔：缓冲默认周期约 10 ms，5 ms 看一次不丢也不忙等。
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// 录音线程自停上限：与状态机 90 秒上限对齐，松开事件与状态机
/// 都救不回时麦克风也不能一直开着。
const MAX_CAPTURE: Duration = Duration::from_secs(90);

/// 原始字节队列上限（约 48 kHz 立体声 f32 的 2.7 秒）：状态机
/// 推进慢时丢最旧的，不无界积压。
const MAX_QUEUE_BYTES: usize = 1 << 20;

/// `stop` 等录音线程退出的上限：超时 detach 后台 join，
/// 不阻塞 Router（设备卡死时 WASAPI 调用可能久不返回）。
const STOP_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct WasapiRecorder {
    stop: Option<Arc<AtomicBool>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Recorder for WasapiRecorder {
    fn start(&mut self, events: SyncSender<RecordEvent>) -> Result<(), String> {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("qingjian-voice-record".to_owned())
            .spawn(move || {
                if let Err(error) = capture_loop(&events, &thread_stop) {
                    send_reliable(&events, RecordEvent::Error(error));
                }
                send_reliable(&events, RecordEvent::Stopped);
            })
            .map_err(|error| format!("开不了录音线程：{error}"))?;
        self.stop = Some(stop);
        self.thread = Some(thread);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        // 限时 join：等不到就 detach 到后台 joiner 线程，
        // Router 不被卡死的设备拖住；旧线程已收到停机标志，
        // 共享模式下与新一段短暂并存无碍。
        if let Some(thread) = self.thread.take() {
            let (done_sender, done) = std::sync::mpsc::channel();
            let spawned = thread::Builder::new()
                .name("qingjian-voice-record-join".to_owned())
                .spawn(move || {
                    let _ = thread.join();
                    let _ = done_sender.send(());
                });
            match spawned {
                Ok(_) => {
                    if done.recv_timeout(STOP_JOIN_TIMEOUT).is_err() {
                        tracing::warn!("录音线程停机超时，后台继续等它退出");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "开不了录音 join 线程，录音线程 detach");
                }
            }
        }
    }
}

/// 录音主循环。出错返回给用户看的一句话；正常停（`stop` 置位且尾巴读完）返回 `Ok`。
/// `Stopped` / `Error` 必须送达：通道满时限时重试（状态机在
/// 推进就会腾出位置），接收端没了就放弃。
fn send_reliable(events: &SyncSender<RecordEvent>, mut event: RecordEvent) {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match events.try_send(event) {
            Ok(()) => return,
            Err(TrySendError::Full(returned)) => {
                event = returned;
                if Instant::now() >= deadline {
                    tracing::warn!("录音收尾事件送不出（通道满），放弃");
                    return;
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
}

fn capture_loop(events: &SyncSender<RecordEvent>, stop: &AtomicBool) -> Result<(), String> {
    // COM 初始化失败（已是别的 apartment 等）也继续试：枚举设备会把真错误报出来。
    let _ = wasapi::initialize_mta();
    let enumerator = DeviceEnumerator::new().map_err(|error| format!("找不到音频设备：{error}"))?;
    let device = enumerator
        .get_default_device(Direction::Capture)
        .map_err(|error| format!("没有可用的麦克风：{error}"))?;
    let mut client = device
        .get_iaudioclient()
        .map_err(|error| format!("打不开麦克风：{error}"))?;
    let (default_period, _) = client
        .get_device_period()
        .map_err(|error| format!("读不到麦克风周期：{error}"))?;

    // 先试自动转换拿 16 kHz 单声道 f32；拒绝就退回 mix format 自己转。
    let desired = WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, 1, None);
    let autoconvert = StreamMode::PollingShared {
        autoconvert: true,
        buffer_duration_hns: default_period,
    };
    let format = match client.initialize_client(&desired, Direction::Capture, autoconvert, None) {
        Ok(()) => desired,
        Err(error) => {
            tracing::warn!(%error, "WASAPI 自动转换被拒，退回 mix format");
            // initialize 失败后 client 不能再用，重新开一个。
            let mut retry = device
                .get_iaudioclient()
                .map_err(|error| format!("打不开麦克风：{error}"))?;
            let mix = retry
                .get_mixformat()
                .map_err(|error| format!("读不到麦克风格式：{error}"))?;
            let plain = StreamMode::PollingShared {
                autoconvert: false,
                buffer_duration_hns: default_period,
            };
            retry
                .initialize_client(&mix, Direction::Capture, plain, None)
                .map_err(|error| format!("麦克风格式不支持：{error}"))?;
            client = retry;
            mix
        }
    };

    let channels = usize::from(format.get_nchannels()).max(1);
    let rate = format.get_samplespersec();
    let bits = format.get_bitspersample();
    let sample_type = format
        .get_subformat()
        .map_err(|_| "麦克风格式不支持（不是 PCM / 浮点）".to_owned())?;
    if !matches!(
        (sample_type, bits),
        (SampleType::Float, 32) | (SampleType::Int, 16) | (SampleType::Int, 32)
    ) {
        return Err(format!("麦克风格式不支持（{sample_type:?} {bits} 位）"));
    }
    tracing::debug!(rate, channels, bits, ?sample_type, "语音录音格式");

    let capture = client
        .get_audiocaptureclient()
        .map_err(|error| format!("打不开录音通道：{error}"))?;
    client
        .start_stream()
        .map_err(|error| format!("麦克风启动失败：{error}"))?;

    let bytes_per_sample = usize::from(bits / 8);
    let frame_bytes = channels * bytes_per_sample;
    let mut queue: VecDeque<u8> = VecDeque::new();
    let started = Instant::now();
    let mut dropped_chunks = 0u64;
    let result = loop {
        if started.elapsed() >= MAX_CAPTURE {
            tracing::warn!("录音达到 90 秒上限，线程自停");
            break Ok(());
        }
        if let Err(error) = capture.read_from_device_to_deque(&mut queue) {
            break Err(format!("录音中断（麦克风被拔掉？）：{error}"));
        }
        if queue.len() > MAX_QUEUE_BYTES {
            let excess = queue.len() - MAX_QUEUE_BYTES;
            queue.drain(..excess);
            tracing::warn!(excess, "录音原始队列超限，丢最旧字节");
        }
        // 只交完整的帧，半帧留到下一轮拼。
        let whole = queue.len() / frame_bytes * frame_bytes;
        if whole > 0 {
            let bytes: Vec<u8> = queue.drain(..whole).collect();
            let samples = decode(&bytes, channels, bits, sample_type, rate);
            if !samples.is_empty() {
                match events.try_send(RecordEvent::Samples(samples)) {
                    Ok(()) => {}
                    // 通道满（状态机推进慢）：丢这一块计数，
                    // 不阻塞录音线程、不无界积压。
                    Err(TrySendError::Full(_)) => {
                        dropped_chunks += 1;
                        if dropped_chunks % 200 == 1 {
                            tracing::warn!(dropped_chunks, "采样通道满，丢块");
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        break Ok(()); // 状态机已作废这一段，没人收了
                    }
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            // 停之前再读一轮尾巴：stop_stream 之后缓冲里剩的还读得到。
            let _ = client.stop_stream();
            if capture.read_from_device_to_deque(&mut queue).is_ok() {
                let whole = queue.len() / frame_bytes * frame_bytes;
                if whole > 0 {
                    let bytes: Vec<u8> = queue.drain(..whole).collect();
                    let samples = decode(&bytes, channels, bits, sample_type, rate);
                    if !samples.is_empty() {
                        let _ = events.try_send(RecordEvent::Samples(samples));
                    }
                }
            }
            break Ok(());
        }
        thread::sleep(POLL_INTERVAL);
    };
    let _ = client.stop_stream();
    result
}

/// 原始字节 → 16 kHz 单声道 i16：按格式解出 f32、混声道、重采样。
fn decode(
    bytes: &[u8],
    channels: usize,
    bits: u16,
    sample_type: SampleType,
    rate: u32,
) -> Vec<i16> {
    let floats: Vec<f32> = match (sample_type, bits) {
        (SampleType::Float, 32) => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect(),
        (SampleType::Int, 16) => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| f32::from(i16::from_le_bytes(*chunk)) / 32768.0)
            .collect(),
        (SampleType::Int, 32) => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| (f64::from(i32::from_le_bytes(*chunk)) / 2147483648.0) as f32)
            .collect(),
        _ => return Vec::new(),
    };
    resample_to_16k(&downmix_to_mono_i16(&floats, channels), rate)
}
