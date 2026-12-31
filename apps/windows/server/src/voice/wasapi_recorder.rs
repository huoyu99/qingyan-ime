//! WASAPI 录音线程：默认麦克风，共享模式。
//!
//! 先试自动转换（autoconvert）直接拿 16 kHz 单声道 f32，系统音频引擎做重采样与
//! 声道混合；个别驱动拒绝自动转换时退回设备 mix format 自己混声道 + 重采样
//! （[`super::recorder`] 的纯函数）。轮询模式读缓冲，`stop` 置标志；
//! 初始化各阶段、启流前、每轮读取前都查标志，取消后不开设备流、
//! 不读新采样，只排空停流前已缓存的尾巴，再发 `Stopped`。
//! COM 在录音线程里初始化，WASAPI 对象不出线程。
//!
//! 注意：Router 的 join 等待上限（500 ms）只是不阻塞 Router，
//! 超时 detach 不保证旧采集线程 / 设备流已经停止；WASAPI 的
//! init / read / stop 调用本身可能耗时，采集延迟没有代码层
//! 可证的上限。真实设备释放与系统麦克风图标时序靠停机日志
//! 和集中真机测，不凭图标推断根因。
//!
//! 时序日志（量化麦克风开 / 关残留多久）：`start` 请求、设备流
//! 启动、首块采样交回；`stop` 请求、最后采样交回、`stop_stream`
//! 返回、录音线程退出（设备对象已释放）、join 结果，各记相对
//! 毫秒。只记时间与状态（采样个数、退出原因），不记音频内容。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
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

/// 一段录音的停机时序：Router 线程记 `stop` 请求时刻，录音线程
/// 记最后采样交回时刻，两边共享一份。只存时刻与采样个数，
/// 不存音频内容。
#[derive(Default)]
struct StopTiming {
    /// `start` 请求时刻（Router 线程记）：启动残留从这一刻起算。
    start_requested: Option<Instant>,

    /// 设备流真正启动的时刻（录音线程记）：与首块采样一起
    /// 量化「按下到麦克风真开 / 真收到声音」的延迟。
    stream_started: Option<Instant>,

    /// 首块采样成功交回状态机的时刻。
    first_sample: Option<Instant>,

    /// `stop` 首次被调用的时刻（重复 `stop` 不覆盖）。
    requested: Option<Instant>,

    /// 最后一块采样成功交回状态机的时刻与个数。
    last_sample: Option<Instant>,
    last_sample_count: usize,
}

type SharedStopTiming = Arc<Mutex<StopTiming>>;

fn with_timing<R>(timing: &SharedStopTiming, step: impl FnOnce(&mut StopTiming) -> R) -> R {
    // 锁中毒也照常取（同 mouse_hook）：临界区只有时刻赋值，不 panic。
    let mut guard = timing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    step(&mut guard)
}

/// `since` 距今毫秒；没记过为 `None`（日志字段照实报缺失，不编 0）。
fn elapsed_ms(since: Option<Instant>) -> Option<u64> {
    since.map(|at| at.elapsed().as_millis() as u64)
}

/// 记下 `stop` 请求时刻（首次为准），返回这一刻的时序快照供日志。
fn note_stop_requested(timing: &SharedStopTiming) -> (Option<Instant>, Option<Instant>, usize) {
    with_timing(timing, |timing| {
        let requested = *timing.requested.get_or_insert_with(Instant::now);
        (
            Some(requested),
            timing.last_sample,
            timing.last_sample_count,
        )
    })
}

fn note_sample_sent(timing: &SharedStopTiming, count: usize) {
    with_timing(timing, |timing| {
        let now = Instant::now();
        if timing.first_sample.is_none() {
            timing.first_sample = Some(now);
            tracing::info!(
                start_request_to_first_sample_ms = ?elapsed_ms(timing.start_requested),
                stream_start_to_first_sample_ms = ?elapsed_ms(timing.stream_started),
                sample_count = count,
                "麦克风首块采样交回"
            );
        }
        timing.last_sample = Some(now);
        timing.last_sample_count = count;
    });
}

/// 记下设备流启动时刻并记启动延迟日志（只记时间，不记内容）。
fn note_stream_started(timing: &SharedStopTiming) {
    with_timing(timing, |timing| {
        timing.stream_started = Some(Instant::now());
        tracing::info!(
            start_request_to_stream_start_ms = ?elapsed_ms(timing.start_requested),
            "麦克风设备流已启动"
        );
    });
}

fn timing_snapshot(timing: &SharedStopTiming) -> (Option<Instant>, Option<Instant>, usize) {
    with_timing(timing, |timing| {
        (
            timing.requested,
            timing.last_sample,
            timing.last_sample_count,
        )
    })
}

/// 取消标志是否已置位。初始化、启流、每轮读取之前都查：
/// `stop` 置位后不许再开设备流、也不许再读新采样。注意这
/// 只保证「查到之后不再动作」；WASAPI 调用本身（init / read /
/// stop）可能耗时，Router 的 join 等待上限不等于采集已停。
fn is_cancelled(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

/// 初始化阶段的取消检查点：已取消就记日志并返回 `true`，
/// 调用方直接收尾，设备流从未开启。
fn cancelled_before_start(stop: &AtomicBool, stage: &'static str) -> bool {
    if is_cancelled(stop) {
        tracing::info!(stage, "录音在启流前已取消，不开设备流");
        true
    } else {
        false
    }
}

/// 取消门控：未取消才执行 `action`（启流 / 读取），已取消
/// 返回 `None` 且绝不调用。快速松键、初始化慢时松键都走这道门。
fn run_unless_cancelled<T>(stop: &AtomicBool, action: impl FnOnce() -> T) -> Option<T> {
    if is_cancelled(stop) {
        None
    } else {
        Some(action())
    }
}

/// 记录 `stop_stream` 结果：失败必须留痕（此前返回值被忽略，
/// 设备到底停没停无从判断）。返回是否成功。
fn note_stop_stream<E: std::fmt::Display>(result: Result<(), E>, stage: &'static str) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(stage, %error, "stop_stream 失败，设备可能未停");
            false
        }
    }
}

#[derive(Default)]
pub struct WasapiRecorder {
    stop: Option<Arc<AtomicBool>>,
    thread: Option<thread::JoinHandle<()>>,
    timing: Option<SharedStopTiming>,
}

impl Recorder for WasapiRecorder {
    fn start(&mut self, events: SyncSender<RecordEvent>) -> Result<(), String> {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let timing: SharedStopTiming = Arc::new(Mutex::new(StopTiming {
            start_requested: Some(Instant::now()),
            ..StopTiming::default()
        }));
        let thread_timing = Arc::clone(&timing);
        let thread = thread::Builder::new()
            .name("qingjian-voice-record".to_owned())
            .spawn(move || {
                let result = capture_loop(&events, &thread_stop, &thread_timing);
                // capture_loop 返回即 WASAPI 对象（client / capture）
                // 已在本线程释放：这一记是设备真正松手的时刻。
                let (requested, last_sample, last_sample_count) = timing_snapshot(&thread_timing);
                if requested.is_some() || last_sample.is_some() {
                    tracing::info!(
                        stop_request_to_release_ms = ?elapsed_ms(requested),
                        last_sample_age_ms = ?elapsed_ms(last_sample),
                        last_sample_count,
                        capture_ok = result.is_ok(),
                        "录音线程退出，设备已释放"
                    );
                }
                if let Err(error) = result {
                    send_reliable(&events, RecordEvent::Error(error));
                }
                send_reliable(&events, RecordEvent::Stopped);
            })
            .map_err(|error| format!("开不了录音线程：{error}"))?;
        self.stop = Some(stop);
        self.thread = Some(thread);
        self.timing = Some(timing);
        Ok(())
    }

    fn stop(&mut self) {
        let timing = self.timing.take();
        let stop = self.stop.take();
        let thread = self.thread.take();
        if timing.is_none() && stop.is_none() && thread.is_none() {
            return; // 没在录：空转不记日志（收尾路径会重复调 stop）
        }
        // 先记请求时刻再置标志：残留时长从这一刻起算。
        let (requested, last_sample, last_sample_count) = match &timing {
            Some(timing) => note_stop_requested(timing),
            None => (Some(Instant::now()), None, 0),
        };
        tracing::info!(
            last_sample_age_ms = ?elapsed_ms(last_sample),
            last_sample_count,
            "录音停止请求"
        );
        if let Some(stop) = stop {
            stop.store(true, Ordering::Relaxed);
        }
        // 限时 join：等不到就 detach 到后台 joiner 线程，
        // Router 不被卡死的设备拖住；旧线程已收到停机标志，
        // 共享模式下与新一段短暂并存无碍。
        if let Some(thread) = thread {
            let join_started = Instant::now();
            let (done_sender, done) = std::sync::mpsc::channel();
            let spawned = thread::Builder::new()
                .name("qingjian-voice-record-join".to_owned())
                .spawn(move || {
                    let _ = thread.join();
                    let _ = done_sender.send(());
                });
            match spawned {
                Ok(_) => {
                    if done.recv_timeout(STOP_JOIN_TIMEOUT).is_ok() {
                        tracing::info!(
                            join_wait_ms = join_started.elapsed().as_millis() as u64,
                            stop_request_to_join_ms = ?elapsed_ms(requested),
                            "录音线程已 join"
                        );
                    } else {
                        tracing::warn!(
                            join_wait_ms = join_started.elapsed().as_millis() as u64,
                            stop_request_to_join_ms = ?elapsed_ms(requested),
                            "录音线程停机超时，后台继续等它退出"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        stop_request_to_join_ms = ?elapsed_ms(requested),
                        "开不了录音 join 线程，录音线程 detach"
                    );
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

fn capture_loop(
    events: &SyncSender<RecordEvent>,
    stop: &AtomicBool,
    timing: &SharedStopTiming,
) -> Result<(), String> {
    // 线程排队期间就已松键/取消：连设备都不枚举。
    if cancelled_before_start(stop, "before_enumerate") {
        return Ok(());
    }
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
    // 初始化耗时期间松键：不再往下 initialize / 启流。
    if cancelled_before_start(stop, "before_initialize") {
        return Ok(());
    }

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

    if cancelled_before_start(stop, "before_capture_client") {
        return Ok(());
    }
    let capture = client
        .get_audiocaptureclient()
        .map_err(|error| format!("打不开录音通道：{error}"))?;
    // 启流前最后一道门：初始化再慢，取消后也绝不开设备流。
    match run_unless_cancelled(stop, || client.start_stream()) {
        None => {
            tracing::info!("录音在启流前已取消，不开设备流");
            return Ok(());
        }
        Some(result) => result.map_err(|error| format!("麦克风启动失败：{error}"))?,
    }
    note_stream_started(timing);

    let bytes_per_sample = usize::from(bits / 8);
    let frame_bytes = channels * bytes_per_sample;
    let mut queue: VecDeque<u8> = VecDeque::new();
    let started = Instant::now();
    let mut dropped_chunks = 0u64;
    // 停机时序日志的退出原因与尾巴采样数（只记状态，不记内容）。
    let mut exit_reason = "stop_requested";
    let mut tail_sample_count = 0usize;
    let mut tail_dropped = false;
    let mut stop_stream_ok = false;
    let mut stream_stop_attempted = false;
    let result = loop {
        // 读前取消检查：stop 置位后不再读新采样。先 stop_stream
        // 保证设备不再采新数据，之后只排空停流前已缓存的尾巴
        // （尾巴的真实采样时间在停流之前）。
        if is_cancelled(stop) {
            let stop_observed = Instant::now();
            stream_stop_attempted = true;
            stop_stream_ok = note_stop_stream(client.stop_stream(), "stop_requested");
            if capture.read_from_device_to_deque(&mut queue).is_ok() {
                let whole = queue.len() / frame_bytes * frame_bytes;
                if whole > 0 {
                    let bytes: Vec<u8> = queue.drain(..whole).collect();
                    let samples = decode(&bytes, channels, bits, sample_type, rate);
                    if !samples.is_empty() {
                        tail_sample_count = samples.len();
                        match events.try_send(RecordEvent::Samples(samples)) {
                            Ok(()) => note_sample_sent(timing, tail_sample_count),
                            Err(_) => tail_dropped = true,
                        }
                    }
                }
            }
            let (requested, last_sample, _) = timing_snapshot(timing);
            tracing::info!(
                stop_request_to_observed_ms = ?elapsed_ms(requested),
                stop_stream_and_tail_ms = stop_observed.elapsed().as_millis() as u64,
                stop_stream_ok,
                last_sample_age_ms = ?elapsed_ms(last_sample),
                tail_sample_count,
                tail_dropped,
                "录音停机标志已处理，尾巴读完"
            );
            break Ok(());
        }
        if started.elapsed() >= MAX_CAPTURE {
            tracing::warn!("录音达到 90 秒上限，线程自停");
            exit_reason = "max_capture";
            break Ok(());
        }
        if let Err(error) = capture.read_from_device_to_deque(&mut queue) {
            exit_reason = "read_error";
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
                let count = samples.len();
                match events.try_send(RecordEvent::Samples(samples)) {
                    Ok(()) => note_sample_sent(timing, count),
                    // 通道满（状态机推进慢）：丢这一块计数，
                    // 不阻塞录音线程、不无界积压。
                    Err(TrySendError::Full(_)) => {
                        dropped_chunks += 1;
                        if dropped_chunks % 200 == 1 {
                            tracing::warn!(dropped_chunks, "采样通道满，丢块");
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        exit_reason = "receiver_disconnected";
                        break Ok(()); // 状态机已作废这一段，没人收了
                    }
                }
            }
        }
        thread::sleep(POLL_INTERVAL);
    };
    // 停机路径已 stop_stream 过的不重复停；其余退出（上限 /
    // 读错 / 接收端没了）在这里停，失败同样留痕。
    if !stream_stop_attempted {
        stop_stream_ok = note_stop_stream(client.stop_stream(), exit_reason);
    }
    // 显式按序释放设备对象，不等函数返回的隐式 drop：
    // 系统麦克风指示跟 stream/client 生命周期走，松键后尽快松手。
    drop(capture);
    drop(client);
    drop(device);
    drop(enumerator);
    let (requested, last_sample, last_sample_count) = timing_snapshot(timing);
    tracing::info!(
        exit_reason,
        stop_stream_ok,
        stop_request_to_stream_stopped_ms = ?elapsed_ms(requested),
        last_sample_age_ms = ?elapsed_ms(last_sample),
        last_sample_count,
        tail_sample_count,
        tail_dropped,
        dropped_chunks,
        "录音流已停"
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_timing_first_request_wins_and_tracks_last_sample() {
        let timing: SharedStopTiming = Arc::new(Mutex::new(StopTiming {
            start_requested: Some(Instant::now()),
            ..StopTiming::default()
        }));
        // 还没停过、没交过采样：快照全空，日志照实报缺失
        assert_eq!(timing_snapshot(&timing), (None, None, 0));
        note_sample_sent(&timing, 80);
        let (requested, last_sample, count) = note_stop_requested(&timing);
        assert!(requested.is_some());
        assert!(last_sample.is_some());
        assert_eq!(count, 80);
        // 重复 stop 不覆盖首次请求时刻（残留从首次起算）
        let (again, _, _) = note_stop_requested(&timing);
        assert_eq!(again, requested);
        // 尾巴采样更新最后采样个数
        note_sample_sent(&timing, 16);
        assert_eq!(timing_snapshot(&timing).2, 16);
    }

    #[test]
    fn start_timing_tracks_stream_and_first_sample() {
        let timing: SharedStopTiming = Arc::new(Mutex::new(StopTiming {
            start_requested: Some(Instant::now()),
            ..StopTiming::default()
        }));
        note_stream_started(&timing);
        note_sample_sent(&timing, 160);
        note_sample_sent(&timing, 160);
        with_timing(&timing, |timing| {
            assert!(timing.stream_started.is_some());
            let first = timing.first_sample.expect("首块采样应记时刻");
            // 第二块不覆盖首块时刻，last_sample 照常更新。
            assert!(timing.last_sample.is_some_and(|last| last >= first));
        });
    }

    #[test]
    fn elapsed_ms_none_stays_none() {
        assert_eq!(elapsed_ms(None), None);
        assert!(elapsed_ms(Some(Instant::now())).is_some());
    }

    #[test]
    fn quick_release_before_start_never_starts_stream() {
        // 快速松键：线程还没启流 stop 已置位，启流动作不许执行
        let stop = AtomicBool::new(true);
        let mut started = 0;
        let result = run_unless_cancelled(&stop, || {
            started += 1;
        });
        assert_eq!(result, None);
        assert_eq!(started, 0);
        assert!(cancelled_before_start(&stop, "test"));
    }

    #[test]
    fn cancel_during_slow_init_never_starts_stream() {
        // 延迟初始化：init 期间松键置位，启流门控必须拦下
        let stop = AtomicBool::new(false);
        assert!(!cancelled_before_start(&stop, "test"));
        // 模拟慢初始化中途收到 stop
        stop.store(true, Ordering::Relaxed);
        let mut started = 0;
        assert_eq!(
            run_unless_cancelled(&stop, || {
                started += 1;
            }),
            None
        );
        assert_eq!(started, 0);
    }

    #[test]
    fn cancel_before_read_never_reads_new_samples() {
        // 读前取消：stop 置位后读取动作不许执行（只排空已缓存尾巴）
        let stop = AtomicBool::new(false);
        let mut reads = 0;
        assert_eq!(
            run_unless_cancelled(&stop, || {
                reads += 1;
            }),
            Some(())
        );
        stop.store(true, Ordering::Relaxed);
        assert!(is_cancelled(&stop));
        assert_eq!(
            run_unless_cancelled(&stop, || {
                reads += 1;
            }),
            None
        );
        assert_eq!(reads, 1);
    }

    #[test]
    fn stop_stream_failure_is_reported_not_swallowed() {
        assert!(note_stop_stream(Ok::<(), &str>(()), "test"));
        assert!(!note_stop_stream(Err("device gone"), "test"));
    }
}
