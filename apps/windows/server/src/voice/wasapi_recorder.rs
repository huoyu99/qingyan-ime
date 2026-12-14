//! WASAPI 录音线程：默认麦克风，共享模式。
//!
//! 先试自动转换（autoconvert）直接拿 16 kHz 单声道 f32，系统音频引擎做重采样与
//! 声道混合；个别驱动拒绝自动转换时退回设备 mix format 自己混声道 + 重采样
//! （[`super::recorder`] 的纯函数）。轮询模式读缓冲，`stop` 置标志，线程把尾巴
//! 读完交回再发 `Stopped`。COM 在录音线程里初始化，WASAPI 对象不出线程。

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

use super::recorder::{RecordEvent, Recorder, SAMPLE_RATE, downmix_to_mono_i16, resample_to_16k};

/// 轮询间隔：缓冲默认周期约 10 ms，5 ms 看一次不丢也不忙等。
const POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Default)]
pub struct WasapiRecorder {
    stop: Option<Arc<AtomicBool>>,
}

impl Recorder for WasapiRecorder {
    fn start(&mut self, events: Sender<RecordEvent>) -> Result<(), String> {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        thread::Builder::new()
            .name("qingjian-voice-record".to_owned())
            .spawn(move || {
                if let Err(error) = capture_loop(&events, &thread_stop) {
                    let _ = events.send(RecordEvent::Error(error));
                }
                let _ = events.send(RecordEvent::Stopped);
            })
            .map_err(|error| format!("开不了录音线程：{error}"))?;
        self.stop = Some(stop);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// 录音主循环。出错返回给用户看的一句话；正常停（`stop` 置位且尾巴读完）返回 `Ok`。
fn capture_loop(events: &Sender<RecordEvent>, stop: &AtomicBool) -> Result<(), String> {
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
    let desired = WaveFormat::new(32, 32, &SampleType::Float, SAMPLE_RATE as usize, 1, None);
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
    let result = loop {
        if let Err(error) = capture.read_from_device_to_deque(&mut queue) {
            break Err(format!("录音中断（麦克风被拔掉？）：{error}"));
        }
        // 只交完整的帧，半帧留到下一轮拼。
        let whole = queue.len() / frame_bytes * frame_bytes;
        if whole > 0 {
            let bytes: Vec<u8> = queue.drain(..whole).collect();
            let samples = decode(&bytes, channels, bits, sample_type, rate);
            if !samples.is_empty() && events.send(RecordEvent::Samples(samples)).is_err() {
                break Ok(()); // 状态机已作废这一段，没人收了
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
                        let _ = events.send(RecordEvent::Samples(samples));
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
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes(chunk.try_into().expect("4 字节")))
            .collect(),
        (SampleType::Int, 16) => bytes
            .chunks_exact(2)
            .map(|chunk| f32::from(i16::from_le_bytes(chunk.try_into().expect("2 字节"))) / 32768.0)
            .collect(),
        (SampleType::Int, 32) => bytes
            .chunks_exact(4)
            .map(|chunk| {
                (f64::from(i32::from_le_bytes(chunk.try_into().expect("4 字节"))) / 2147483648.0)
                    as f32
            })
            .collect(),
        _ => return Vec::new(),
    };
    resample_to_16k(&downmix_to_mono_i16(&floats, channels), rate)
}
