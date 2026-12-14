//! 离线识别出错。

use std::fmt;

/// 识别失败的原因。文案分两层：`Display` 给日志，[`Self::describe`] 给用户看一句话，
/// 与云端 `VoiceError` 同一惯例。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfflineVoiceError {
    /// 模型文件不在（没下载或被删）。
    ModelMissing,

    /// 模型路径不是 UTF-8，sherpa-onnx 的路径参数是 String，给不了。
    ModelPathNotUtf8,

    /// 模型文件在但识别器建不出来（文件损坏、版本不配等）。
    /// sherpa-onnx 的 `create()` 失败只回 `None`、没有详情，只能报到这一层。
    ModelLoadFailed,

    /// 一段录音太短或识别结果为空。
    NoSpeech,

    /// 识别线程没交结果就走了（不该发生）。
    Closed,
}

impl OfflineVoiceError {
    /// 给用户看的一句话。
    pub fn describe(&self) -> String {
        match self {
            Self::ModelMissing => "离线语音模型还没下载".to_owned(),
            Self::ModelPathNotUtf8 => "离线语音模型路径无法识别".to_owned(),
            Self::ModelLoadFailed => "离线语音模型加载失败，试试重新下载".to_owned(),
            Self::NoSpeech => "没听到声音".to_owned(),
            Self::Closed => "离线语音识别已停止".to_owned(),
        }
    }
}

impl fmt::Display for OfflineVoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::ModelMissing => "offline voice model files missing",
            Self::ModelPathNotUtf8 => "offline voice model path is not valid UTF-8",
            Self::ModelLoadFailed => "failed to create sherpa-onnx offline recognizer",
            Self::NoSpeech => "no speech recognized",
            Self::Closed => "offline voice worker closed before the final result",
        };
        f.write_str(text)
    }
}

impl std::error::Error for OfflineVoiceError {}
