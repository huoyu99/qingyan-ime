//! 语音输入（Windows Server 侧）：录音线程 + 状态机 + 识别方装配。
//!
//! 触发路：TSF DLL 在击键 sink 里认 `[voice] hotkey`（缺省 Ctrl + Shift + 空格），按下 /
//! 抬起经协议 `VoiceKey` 报来；右键长按由 Server 自己的低级鼠标钩子
//! （`mouse_hook`）认，事件经通道报给 Router。Router 持有 `VoiceSession`，
//! 最终文本经 `Update.commit` 交回 DLL 上屏。识别只跑在 Server 进程，绝不进 DLL。
//! 离线模型由用户确认后下载到模型目录（设置页下一批），本模块只读不下载。

pub mod mouse_hook;
mod recorder;
mod state;
#[cfg(windows)]
mod wasapi_recorder;

use std::path::PathBuf;

use qingjian_core::{NoTranscriber, Transcriber};
use qingjian_platform::{UserDirs, VoiceConfig, VoiceProvider};
use qingjian_voice_offline::OfflineTranscriber;

pub use mouse_hook::{MouseHook, MouseVoice};
pub use recorder::{RecordEvent, Recorder, SAMPLE_RATE};
pub use state::{VoiceOutcome, VoiceSession};

/// 离线模型在 `UserDirs::models()` 下的子目录名。
pub const MODEL_SUBDIR: &str = "sensevoice";

/// 离线模型目录：`[voice] model_dir` 写了就用它，否则用户数据目录
/// `downloads/models/sensevoice/`；两个都没有（拿不到用户目录）为 `None`。
pub fn model_dir(config: &VoiceConfig, user: Option<&UserDirs>) -> Option<PathBuf> {
    let override_dir = config.model_dir.trim();
    if !override_dir.is_empty() {
        return Some(PathBuf::from(override_dir));
    }
    user.map(|user| user.models().join(MODEL_SUBDIR))
}

/// 按 `[voice]` 构造识别方：关着、云端还没接（M2）、或拿不到模型目录时退回
/// [`NoTranscriber`] 并记清原因，触发时状态里能看到。离线模型文件还没下载时
/// 照样构造（`available()` 每次现查文件，下完不用重启就能用）。
pub fn build_transcriber(config: &VoiceConfig, user: Option<&UserDirs>) -> Box<dyn Transcriber> {
    if !config.enabled {
        tracing::info!("语音输入未开启（[voice] enabled = false）");
        return Box::new(NoTranscriber);
    }
    match config.provider {
        VoiceProvider::Offline => match model_dir(config, user) {
            Some(dir) => {
                let transcriber = OfflineTranscriber::new(dir.clone());
                if transcriber.available() {
                    tracing::info!(dir = %dir.display(), "离线语音已接入（SenseVoice）");
                } else {
                    tracing::info!(
                        dir = %dir.display(),
                        "离线语音模型还没下载，触发时提示去设置页下载"
                    );
                }
                Box::new(transcriber)
            }
            None => {
                tracing::warn!("拿不到用户数据目录，离线语音模型无处放，语音不可用");
                Box::new(NoTranscriber)
            }
        },
        VoiceProvider::Volcengine => {
            tracing::warn!("云端语音（volcengine）还没接入（M2），语音暂不可用");
            Box::new(NoTranscriber)
        }
    }
}

/// 触发时识别方不可用的原因，给用户看的一句话（本批先记日志 + 状态，
/// 设置页下载引导下一批）。`None` 表示可用。
pub fn unavailable_reason(
    config: &VoiceConfig,
    user: Option<&UserDirs>,
    available: bool,
) -> Option<String> {
    if available {
        return None;
    }
    if !config.enabled {
        return Some("语音输入已关闭（[voice] enabled = false）".to_owned());
    }
    match config.provider {
        VoiceProvider::Volcengine => {
            Some("云端语音还没接入，先把 [voice] provider 改回 offline".to_owned())
        }
        // 浮窗文案不带模型路径：完整路径横跨近全宽且暴露用户名（真机反馈），
        // 路径只留启动日志与设置页详情。设置页语音页有下载入口，文案属实。
        VoiceProvider::Offline => match model_dir(config, user) {
            Some(_dir) => Some("语音模型未下载，请在设置中下载后使用。".to_owned()),
            None => Some("拿不到用户数据目录，离线语音模型无处放".to_owned()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_dir_override_wins_and_default_uses_user_models() {
        let user = UserDirs::at(PathBuf::from("/data/qingjian"));
        let mut config = VoiceConfig::default();
        assert_eq!(
            model_dir(&config, Some(&user)),
            Some(PathBuf::from("/data/qingjian/downloads/models/sensevoice"))
        );
        assert_eq!(model_dir(&config, None), None);
        config.model_dir = "  D:/models/sensevoice  ".to_owned();
        assert_eq!(
            model_dir(&config, None),
            Some(PathBuf::from("D:/models/sensevoice"))
        );
    }

    #[test]
    fn unavailable_reason_names_the_fix() {
        let user = UserDirs::at(PathBuf::from("/data/qingjian"));
        let config = VoiceConfig::default();
        assert_eq!(unavailable_reason(&config, Some(&user), true), None);
        let reason = unavailable_reason(&config, Some(&user), false).unwrap();
        assert_eq!(reason, "语音模型未下载，请在设置中下载后使用。");
        // 浮窗不暴露用户名 / 路径（真机：完整路径横跨近全宽）。
        assert!(!reason.contains("sensevoice"), "{reason}");
        assert!(!reason.contains("/data"), "{reason}");
        assert!(!reason.contains('\\'), "{reason}");

        let cloud = VoiceConfig {
            provider: VoiceProvider::Volcengine,
            ..VoiceConfig::default()
        };
        assert!(
            unavailable_reason(&cloud, Some(&user), false)
                .unwrap()
                .contains("offline")
        );
    }
}
