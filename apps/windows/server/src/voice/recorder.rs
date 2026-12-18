//! 录音抽象：状态机只认 [`Recorder`]，真录音在 Windows 的 WASAPI 线程
//! （[`super::wasapi_recorder`]），其余平台是空实现（触发时报「这个平台还没接录音」）。
//! 采样转换（声道混合、重采样、f32 → i16）是纯函数，在这里测，不用真麦克风。

use std::sync::mpsc::SyncSender;

/// 识别要的采样率：SenseVoice 与云端都是 16 kHz 单声道。
pub const SAMPLE_RATE: u32 = 16_000;

/// 录音线程交回给状态机的事。
#[derive(Debug)]
pub enum RecordEvent {
    /// 一截 16 kHz 单声道 i16 采样。
    Samples(Vec<i16>),

    /// 录音出错（没麦克风、设备被拔、格式不支持……），给用户看的一句话。之后不再有事件。
    Error(String),

    /// 录音线程已停，之前采到的采样都已交完。
    Stopped,
}

/// 一段录音的开关。`start` 开录音线程，采样经通道交回；`stop` 让它收尾，
/// 尾巴上的采样仍会交回来，最后一条是 [`RecordEvent::Stopped`]。
pub trait Recorder: Send {
    /// 开始录音。开不起来（没设备等）返回给用户看的一句话。
    /// 通道有界（状态机 `sync_channel`）：采样块满时丢块计数，
    /// `Stopped` / `Error` 必须送达（限时重试）。
    fn start(&mut self, events: SyncSender<RecordEvent>) -> Result<(), String>;

    /// 停下录音；没在录时是空转。
    fn stop(&mut self);
}

/// 本平台的录音实现：Windows 用 WASAPI，其余平台暂未接（Server 库要在 Linux / macOS
/// 上编得过、跑测试，语音触发在那些平台只报状态）。
pub fn default_recorder() -> Box<dyn Recorder> {
    #[cfg(windows)]
    {
        Box::new(super::wasapi_recorder::WasapiRecorder::default())
    }
    #[cfg(not(windows))]
    {
        Box::new(NullRecorder)
    }
}

/// 非 Windows 的空录音：开不起来，原因说清。
#[cfg(not(windows))]
struct NullRecorder;

#[cfg(not(windows))]
impl Recorder for NullRecorder {
    fn start(&mut self, _events: SyncSender<RecordEvent>) -> Result<(), String> {
        Err("这个平台还没接录音".to_owned())
    }

    fn stop(&mut self) {}
}

/// f32 采样（-1.0–1.0）转 i16，超界夹住。
#[cfg(any(windows, test))]
pub fn float_to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
}

/// 把一帧多声道 f32 混成单声道 i16（各声道取平均）。`channels` 为 0 或帧不完整时返回空。
#[cfg(any(windows, test))]
pub fn downmix_to_mono_i16(frames: &[f32], channels: usize) -> Vec<i16> {
    if channels == 0 {
        return Vec::new();
    }
    frames
        .chunks_exact(channels)
        .map(|frame| float_to_i16(frame.iter().sum::<f32>() / channels as f32))
        .collect()
}

/// 线性插值重采样到 16 kHz（mix-format 兜底路用：设备给的是 44.1 / 48 kHz 时）。
/// 语音识别对重采样质量不敏感，线性插值够用，不引重采样库。
#[cfg(any(windows, test))]
pub fn resample_to_16k(samples: &[i16], from_rate: u32) -> Vec<i16> {
    if from_rate == SAMPLE_RATE || samples.is_empty() {
        return samples.to_vec();
    }
    if from_rate == 0 {
        return Vec::new();
    }
    let out_len = samples.len() * SAMPLE_RATE as usize / from_rate as usize;
    let step = f64::from(from_rate) / f64::from(SAMPLE_RATE);
    (0..out_len)
        .map(|index| {
            let position = index as f64 * step;
            let base = position.floor() as usize;
            let fraction = position - base as f64;
            let current = f64::from(samples[base.min(samples.len() - 1)]);
            let next = f64::from(samples[(base + 1).min(samples.len() - 1)]);
            (current + (next - current) * fraction).round() as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_conversion_clamps() {
        assert_eq!(float_to_i16(0.0), 0);
        assert_eq!(float_to_i16(1.0), i16::MAX);
        assert_eq!(float_to_i16(-1.0), -i16::MAX);
        assert_eq!(float_to_i16(2.5), i16::MAX);
        assert_eq!(float_to_i16(-2.5), -i16::MAX);
    }

    #[test]
    fn downmix_averages_channels() {
        // 立体声两帧：(1.0 + -1.0) / 2 = 0，(0.5 + 0.5) / 2 = 0.5
        let mono = downmix_to_mono_i16(&[1.0, -1.0, 0.5, 0.5], 2);
        assert_eq!(mono, vec![0, float_to_i16(0.5)]);
        assert!(downmix_to_mono_i16(&[1.0], 0).is_empty());
        // 不完整的尾帧丢掉
        assert_eq!(downmix_to_mono_i16(&[1.0, 0.0, 0.25], 2).len(), 1);
    }

    #[test]
    fn resample_halves_32k_and_keeps_16k() {
        let samples: Vec<i16> = (0..320).map(|i| i as i16).collect();
        let out = resample_to_16k(&samples, 32_000);
        assert_eq!(out.len(), 160);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 2);
        assert_eq!(resample_to_16k(&samples, SAMPLE_RATE), samples);
        assert!(resample_to_16k(&samples, 0).is_empty());
        assert!(resample_to_16k(&[], 48_000).is_empty());
    }
}
