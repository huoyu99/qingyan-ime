//! 离线语音识别：实现 Core 的 [`qingjian_core::Transcriber`]，sherpa-onnx + SenseVoice
//! 在本机识别，录音由壳喂进来，音频不出机器。模型文件由用户确认后下载到模型目录，
//! 本 crate 只读不下载。设计见 `docs/design/voice-and-swipe.md`。
//!
//! 形态仿云端 `qingjian-voice`：接口不阻塞，识别跑在专用后台线程，事件经通道交回。
//! 与云端不同的是线程常驻：识别器懒加载后保活（冷加载数秒），空闲超时释放，
//! 免得每段识别都重新加载两百多 MB 的模型。

mod config;
mod error;
mod transcriber;
mod worker;

pub use config::OfflineVoiceConfig;
pub use error::OfflineVoiceError;
pub use transcriber::OfflineTranscriber;
