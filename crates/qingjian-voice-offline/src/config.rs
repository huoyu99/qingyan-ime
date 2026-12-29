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

    /// 模型文件齐不齐（存在且非空、且不在未提交安装事务中）。
    /// 只查文件不加载，`available()` 靠它，每次调用都读磁盘
    /// 状态、不缓存，这样用户刚下完模型不用重启就能用。
    ///
    /// 与设置页安装方共用 `voice_model_install` 一致性保护
    /// （B09）：安装方持独占锁整组换文件期间拿不到读取共享
    /// 锁、直接报未装好；未提交 journal 在场（崩溃残局）时
    /// 整组可能混搭、报未装好；已提交只剩清理残局与手动装
    /// 的合法模型（无 journal）照常可用。IO 错误不当不存在：
    /// 读不了报未装好并记日志，不把未知状态当完整整组。
    /// 本函数只是快照，真正加载时 worker 另持共享锁跨过
    /// 查文件 + 建识别器，关掉查与用之间的 TOCTOU 窗口。
    pub fn model_ready(&self) -> bool {
        use qingjian_platform::voice_model_install::{model_set_consistent, try_read_guard};
        let guard = match try_read_guard(&self.model_dir) {
            Ok(Some(guard)) => guard,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%error, "离线语音模型目录读取锁拿不到，按未装好处理");
                return false;
            }
        };
        let consistent = match model_set_consistent(&self.model_dir) {
            Ok(consistent) => consistent,
            Err(error) => {
                tracing::warn!(%error, "离线语音模型目录事务状态读不了，按未装好处理");
                false
            }
        };
        let ready = consistent
            && [&self.model_path(), &self.tokens_path()]
                .into_iter()
                .all(|path| {
                    std::fs::metadata(path)
                        .map(|meta| meta.is_file() && meta.len() > 0)
                        .unwrap_or(false)
                });
        // guard 在函数返回时释放：查完整性全程在共享锁内。
        drop(guard);
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qingjian_platform::voice_model_install::{
        COMMIT_MARKER_PREFIX, JOURNAL_PREFIX, write_guard,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_config(tag: &str) -> OfflineVoiceConfig {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qingjian-voice-offline-config-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        std::fs::write(dir.join(OfflineVoiceConfig::MODEL_FILE), b"model").unwrap();
        std::fs::write(dir.join(OfflineVoiceConfig::TOKENS_FILE), b"tokens").unwrap();
        OfflineVoiceConfig::new(dir)
    }

    #[test]
    fn manual_model_without_journal_is_ready() {
        // 已有合法手动模型：无 journal / 标记，照常可用。
        let config = scratch_config("manual");
        assert!(config.model_ready());
        let _ = std::fs::remove_dir_all(&config.model_dir);
    }

    #[test]
    fn uncommitted_journal_blocks_consumer_until_committed() {
        let config = scratch_config("journal");
        let dir = &config.model_dir;
        // 未提交事务：两文件都在也可能是混搭，识别方不用。
        std::fs::write(dir.join(format!("{JOURNAL_PREFIX}7")), b"x 1\n").unwrap();
        assert!(!config.model_ready());
        // 已提交只剩清理残局：新整组完整，可用。
        std::fs::write(dir.join(format!("{COMMIT_MARKER_PREFIX}7")), b"").unwrap();
        assert!(config.model_ready());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn installer_write_guard_blocks_consumer_snapshot() {
        let config = scratch_config("guard");
        // 安装方持独占锁整组换文件期间，识别方快照报未装好，
        // 不读新旧之间；锁释放后恢复。
        let guard = write_guard(&config.model_dir, Duration::ZERO).expect("write guard");
        assert!(!config.model_ready());
        drop(guard);
        assert!(config.model_ready());
        let _ = std::fs::remove_dir_all(&config.model_dir);
    }
}
