//! 离线识别配置。

use std::path::PathBuf;
use std::time::Duration;

/// SenseVoice 模型目录与识别参数。模型目录里须有 [`Self::MODEL_FILE`] 与
/// [`Self::TOKENS_FILE`] 两个文件（用户确认下载后由下载模块装入，本 crate 不下载）。
#[derive(Debug, Clone)]
pub struct OfflineVoiceConfig {
    /// 模型目录，如 `<本机数据>/downloads/models/sensevoice/`。
    pub model_dir: PathBuf,

    /// 识别语言：`auto` / `zh` / `en` / `ja` / `ko` / `yue`，SenseVoice 原生支持。
    pub language: String,

    /// 推理线程数。官方示例默认 2；太高会和输入法抢 CPU。
    pub num_threads: i32,

    /// 逆文本规范化（数字、标点等），SenseVoice 自带标点靠它。
    pub use_itn: bool,

    /// 说话途中多久重解码一次出中间结果。太短费 CPU，太长反馈迟。
    pub partial_interval: Duration,

    /// 识别器加载后空闲多久释放。`None` 表示一直保活到进程结束。
    /// 冷加载实测 2.6–3.3 秒，释放太勤会让每次触发都等加载。
    pub idle_release: Option<Duration>,
}

impl OfflineVoiceConfig {
    pub const MODEL_FILE: &str = "model.int8.onnx";

    pub const TOKENS_FILE: &str = "tokens.txt";

    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self {
            model_dir: model_dir.into(),
            language: "auto".to_owned(),
            num_threads: 2,
            use_itn: true,
            partial_interval: Duration::from_millis(300),
            idle_release: Some(Duration::from_secs(5 * 60)),
        }
    }

    pub fn model_path(&self) -> PathBuf {
        self.model_dir.join(Self::MODEL_FILE)
    }

    pub fn tokens_path(&self) -> PathBuf {
        self.model_dir.join(Self::TOKENS_FILE)
    }

    /// 模型文件齐不齐（存在且非空）。只查文件不加载，
    /// `available()` 和下载状态展示都靠它，每次调用都读磁盘状态、不缓存，
    /// 这样用户刚下完模型不用重启就能用。
    pub fn model_ready(&self) -> bool {
        [&self.model_path(), &self.tokens_path()]
            .into_iter()
            .all(|path| {
                std::fs::metadata(path)
                    .map(|meta| meta.is_file() && meta.len() > 0)
                    .unwrap_or(false)
            })
    }
}
