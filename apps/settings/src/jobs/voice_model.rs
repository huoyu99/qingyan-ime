//! 语音页的后台活：离线模型（SenseVoice）装没装、下载这一趟走到哪一步。
//!
//! 模型不随包分发，用户在语音页确认后才下（下载约 163 MB、装好约 239 MB，
//! FunASR Model License v1.1，确认态里写明署名）。托管还没定（上游仓库还是自有源），
//! 所以 [`SOURCE`] 的地址与哈希先空着：确认下载时明确报「下载源未配置」，
//! 不假装在下。源定下来后把地址、SHA256 与解包格式一起接进 [`download`]，
//! 状态机与界面不用改。
//!
//! 模型目录与 Windows Server 读的是同一处：`[voice] model_dir` 写了用它，
//! 否则用户数据目录 `downloads/models/sensevoice/`，里面放
//! `model.int8.onnx` 与 `tokens.txt` 两个文件。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use bamboo_slip::Waker;
use qingjian_platform::{UserDirs, VoiceConfig};

/// 模型文件与词表文件，Server 的离线识别方按这两个名字读。
pub const MODEL_FILE: &str = "model.int8.onnx";
pub const TOKENS_FILE: &str = "tokens.txt";

/// 装好的模型文件大小（字节），状态行拿它核对装的是不是这一版。
pub const MODEL_BYTES: u64 = 239_233_841;

/// 下载包大小的约数（字节），只用于确认态与进度总量的显示。
// 下载源未接（托管未定），以下为下载接线预留，暂时未用。
#[allow(dead_code)]
pub const DOWNLOAD_BYTES: u64 = 163_000_000;

/// 离线模型在 `UserDirs::models()` 下的子目录名，与 Server 侧一致。
const MODEL_SUBDIR: &str = "sensevoice";

/// 下载源：包的直链与整包 SHA256。托管未定，先空着（见模块说明）。
struct ModelSource {
    url: &'static str,
    sha256: &'static str,
}

const SOURCE: ModelSource = ModelSource {
    url: "",
    sha256: "",
};

impl ModelSource {
    /// 地址与哈希都填了才算配好；只填一半一样不能下（下了没法核对）。
    fn configured(&self) -> bool {
        !self.url.trim().is_empty() && !self.sha256.trim().is_empty()
    }
}

/// 下载源配好了没有。没配好时确认下载直接失败，不进下载态。
pub fn source_configured() -> bool {
    SOURCE.configured()
}

/// 下载这一趟的状态，语音页按它画按钮与进度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceModelState {
    /// 待机：没在下，按钮是「下载模型」（装好了则不显示下载按钮）。
    Idle,
    /// 确认态：大小、署名、需联网写在按钮下面，等用户点「下载」或「暂不下载」。
    Confirming,
    /// 正在下：`total` 为 0 是还没拿到总大小（刚连上）。
    Downloading { done: u64, total: u64 },
    /// 下完了，正在核对 SHA256 并装进模型目录。
    Verifying,
    /// 这一趟装好了。
    Done,
    /// 这一趟失败，原因见 [`FailReason`]，按钮变「重试」。
    Failed(FailReason),
    /// 用户取消了这一趟。
    Cancelled,
}

impl VoiceModelState {
    /// 正在下或正在校验：这时按钮是「取消」，不能再开新的一趟。
    // 下载源未接，预留。
    #[allow(dead_code)]
    pub fn busy(&self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Verifying)
    }
}

/// 下载失败的原因，界面按它翻成人话。
// 下载源未接，Checksum/Network/Io 为接线预留。
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailReason {
    /// 下载源还没配置（托管未定），不是用户的网络问题。
    NotConfigured,
    /// 拿不到用户数据目录，不知道模型装到哪。
    NoDataDir,
    /// 下下来的包 SHA256 对不上，整包作废，不装。
    Checksum,
    /// 网络或服务器出错，细节原样带上。
    Network(String),
    /// 写盘、解包、挪文件出错，细节原样带上。
    Io(String),
}

/// 状态机的事件。转移规则在 [`transition`]，纯逻辑，单测覆盖。
// 下载源未接，Progress/Verify 为接线预留。
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceModelEvent {
    /// 点「下载模型」/「重试」：先进确认态，不直接下。
    Ask,
    /// 确认态点「下载」：源配好了进下载态，没配好当场失败。
    Confirm { configured: bool },
    /// 下载线程报进度。
    Progress { done: u64, total: u64 },
    /// 下完了，开始校验。
    Verify,
    /// 校验通过、装好了。
    Finish,
    /// 这一趟失败。
    Fail(FailReason),
    /// 确认态点「暂不下载」回待机；下载中点「取消」取消这一趟。
    Cancel,
}

/// 状态转移：不合时宜的事件原样返回当前状态（比如取消之后线程迟到的进度与失败，
/// 不能把「已取消」改回去）。
pub fn transition(state: &VoiceModelState, event: VoiceModelEvent) -> VoiceModelState {
    use VoiceModelEvent as Event;
    use VoiceModelState as State;
    match (state, event) {
        (State::Idle | State::Done | State::Failed(_) | State::Cancelled, Event::Ask) => {
            State::Confirming
        }
        (State::Confirming, Event::Confirm { configured: true }) => {
            State::Downloading { done: 0, total: 0 }
        }
        (State::Confirming, Event::Confirm { configured: false }) => {
            State::Failed(FailReason::NotConfigured)
        }
        (State::Downloading { .. }, Event::Progress { done, total }) => State::Downloading {
            done: if total > 0 { done.min(total) } else { done },
            total,
        },
        (State::Downloading { .. }, Event::Verify) => State::Verifying,
        (State::Verifying, Event::Finish) => State::Done,
        (State::Confirming | State::Downloading { .. } | State::Verifying, Event::Fail(reason)) => {
            State::Failed(reason)
        }
        (State::Confirming, Event::Cancel) => State::Idle,
        (State::Downloading { .. } | State::Verifying, Event::Cancel) => State::Cancelled,
        _ => state.clone(),
    }
}

/// 模型目录装没装好，语音页状态行按它显示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelInstall {
    /// 两个文件都在且非空，带各自大小（模型大小与 [`MODEL_BYTES`] 不符时界面会提醒）。
    Installed { model_bytes: u64, tokens_bytes: u64 },
    /// 只装了一半（缺一个，或有一个是空文件），带现有的大小。
    Incomplete {
        model_bytes: Option<u64>,
        tokens_bytes: Option<u64>,
    },
    /// 两个文件都没有。
    Missing,
}

/// 按两个文件的大小判定装没装好：`None` 是文件不存在。
pub fn classify(model_bytes: Option<u64>, tokens_bytes: Option<u64>) -> ModelInstall {
    match (model_bytes, tokens_bytes) {
        (Some(model), Some(tokens)) if model > 0 && tokens > 0 => ModelInstall::Installed {
            model_bytes: model,
            tokens_bytes: tokens,
        },
        (None, None) => ModelInstall::Missing,
        _ => ModelInstall::Incomplete {
            model_bytes,
            tokens_bytes,
        },
    }
}

/// 离线模型目录：`[voice] model_dir` 写了就用它，否则用户数据目录
/// `downloads/models/sensevoice/`；两个都没有（拿不到用户目录）为 `None`。
/// 与 Windows Server 的 `model_dir` 同一规则，改一处要改两处。
pub fn model_dir(config: &VoiceConfig, user: Option<&UserDirs>) -> Option<PathBuf> {
    let override_dir = config.model_dir.trim();
    if !override_dir.is_empty() {
        return Some(PathBuf::from(override_dir));
    }
    user.map(|user| user.models().join(MODEL_SUBDIR))
}

/// 现查模型目录装没装好（每次建页都查，下完不用重启设置就能看到）。
pub fn install_state(dir: &Path) -> ModelInstall {
    let size = |name: &str| {
        std::fs::metadata(dir.join(name))
            .ok()
            .map(|meta| meta.len())
    };
    classify(size(MODEL_FILE), size(TOKENS_FILE))
}

/// 核对下载包的 SHA256：期望值没配是「下载源未配置」，对不上整包作废。
/// 实际算哈希在传输层（源定下来后接），这里只管判定，方便单测。
// 下载源未接，预留。
#[allow(dead_code)]
pub fn verify_sha256(actual_hex: &str, expected_hex: &str) -> Result<(), FailReason> {
    if expected_hex.trim().is_empty() {
        return Err(FailReason::NotConfigured);
    }
    if actual_hex.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        Err(FailReason::Checksum)
    }
}

/// 下载这一趟的把手：状态放共享格里，下载线程改、界面读，改了叫醒窗口重画。
pub struct VoiceModelJob {
    state: Arc<Mutex<VoiceModelState>>,

    /// 用户点了取消：下载线程在数据块之间看它，停下来清掉半成品。
    cancel: Arc<AtomicBool>,

    /// 上次 `take_changed` 报过的状态，用来判断要不要重画。
    seen: VoiceModelState,
}

impl Default for VoiceModelJob {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(VoiceModelState::Idle)),
            cancel: Arc::new(AtomicBool::new(false)),
            seen: VoiceModelState::Idle,
        }
    }
}

impl VoiceModelJob {
    pub fn state(&self) -> VoiceModelState {
        self.state
            .lock()
            .map(|state| state.clone())
            .unwrap_or(VoiceModelState::Idle)
    }

    /// 点「下载模型」：进确认态。
    pub fn ask(&mut self) {
        self.apply(VoiceModelEvent::Ask);
    }

    /// 确认态点「下载」：源没配好当场失败；配好了起下载线程，进度与结果经
    /// 共享状态回来、叫醒窗口（同 `cloud_test` 的模式）。`dir` 是模型目录，
    /// 拿不到就报 [`FailReason::NoDataDir`]。
    pub fn confirm(&mut self, dir: Option<PathBuf>, waker: Option<Waker>) {
        let configured = source_configured();
        self.apply(VoiceModelEvent::Confirm { configured });
        if !configured {
            return;
        }
        let Some(dir) = dir else {
            self.apply(VoiceModelEvent::Fail(FailReason::NoDataDir));
            return;
        };
        self.cancel.store(false, Ordering::SeqCst);
        let state = Arc::clone(&self.state);
        let cancel = Arc::clone(&self.cancel);
        std::thread::spawn(move || {
            let report = |event: VoiceModelEvent| {
                if let Ok(mut current) = state.lock() {
                    *current = transition(&current, event);
                }
                if let Some(waker) = &waker {
                    waker.wake();
                }
            };
            match download(&dir, &cancel, &report) {
                Ok(()) => report(VoiceModelEvent::Finish),
                Err(reason) => report(VoiceModelEvent::Fail(reason)),
            }
        });
    }

    /// 确认态点「暂不下载」或下载中点「取消」。
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.apply(VoiceModelEvent::Cancel);
    }

    /// 状态变了没有（窗口被叫醒时问，变了才重画）。
    pub fn take_changed(&mut self) -> bool {
        let now = self.state();
        if now == self.seen {
            false
        } else {
            self.seen = now;
            true
        }
    }

    fn apply(&self, event: VoiceModelEvent) {
        if let Ok(mut current) = self.state.lock() {
            *current = transition(&current, event);
        }
    }
}

/// 真正的下载：下包 → 报进度 → 校验 SHA256 → 解包进模型目录。
///
/// 托管未定、包的格式（压缩方式、里面目录层级）也就未定，这一层等源定下来
/// 一起接；现在 [`SOURCE`] 是空的，`confirm` 根本走不到这里。先把接口与
/// 取消、进度、校验的约定定死：`report(Progress)` 报字节数，下完
/// `report(Verify)` 再核对，核对用 [`verify_sha256`]，取消看 `cancel` 标志
/// 并清掉半成品，装好才返回 `Ok`（状态机随之进 `Done`）。
fn download(
    _dir: &Path,
    _cancel: &AtomicBool,
    _report: &dyn Fn(VoiceModelEvent),
) -> Result<(), FailReason> {
    Err(FailReason::NotConfigured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_then_confirm_without_source_fails_honestly() {
        let state = transition(&VoiceModelState::Idle, VoiceModelEvent::Ask);
        assert_eq!(state, VoiceModelState::Confirming);
        let state = transition(&state, VoiceModelEvent::Confirm { configured: false });
        assert_eq!(state, VoiceModelState::Failed(FailReason::NotConfigured));
        // 失败后能重新走确认态（「重试」）
        assert_eq!(
            transition(&state, VoiceModelEvent::Ask),
            VoiceModelState::Confirming
        );
    }

    #[test]
    fn confirm_with_source_downloads_verifies_and_finishes() {
        let state = transition(
            &VoiceModelState::Confirming,
            VoiceModelEvent::Confirm { configured: true },
        );
        assert_eq!(state, VoiceModelState::Downloading { done: 0, total: 0 });
        assert!(state.busy());
        let state = transition(
            &state,
            VoiceModelEvent::Progress {
                done: 80,
                total: 100,
            },
        );
        assert_eq!(
            state,
            VoiceModelState::Downloading {
                done: 80,
                total: 100
            }
        );
        // 进度报过头也卡在总量上，进度条不超格
        let state = transition(
            &state,
            VoiceModelEvent::Progress {
                done: 120,
                total: 100,
            },
        );
        assert_eq!(
            state,
            VoiceModelState::Downloading {
                done: 100,
                total: 100
            }
        );
        let state = transition(&state, VoiceModelEvent::Verify);
        assert_eq!(state, VoiceModelState::Verifying);
        assert_eq!(
            transition(&state, VoiceModelEvent::Finish),
            VoiceModelState::Done
        );
    }

    #[test]
    fn cancel_returns_to_idle_from_confirming_and_sticks_while_downloading() {
        assert_eq!(
            transition(&VoiceModelState::Confirming, VoiceModelEvent::Cancel),
            VoiceModelState::Idle
        );
        let downloading = VoiceModelState::Downloading {
            done: 10,
            total: 100,
        };
        let cancelled = transition(&downloading, VoiceModelEvent::Cancel);
        assert_eq!(cancelled, VoiceModelState::Cancelled);
        // 取消之后线程迟到的进度、失败、完成都不能把状态改回去
        for event in [
            VoiceModelEvent::Progress {
                done: 20,
                total: 100,
            },
            VoiceModelEvent::Fail(FailReason::Network("late".to_owned())),
            VoiceModelEvent::Finish,
        ] {
            assert_eq!(transition(&cancelled, event), VoiceModelState::Cancelled);
        }
    }

    #[test]
    fn stray_events_do_not_move_the_state() {
        // 没点下载就确认、待机时报进度、下载中重复点下载，都不该动
        assert_eq!(
            transition(
                &VoiceModelState::Idle,
                VoiceModelEvent::Confirm { configured: true }
            ),
            VoiceModelState::Idle
        );
        assert_eq!(
            transition(
                &VoiceModelState::Idle,
                VoiceModelEvent::Progress { done: 1, total: 2 }
            ),
            VoiceModelState::Idle
        );
        let downloading = VoiceModelState::Downloading { done: 1, total: 2 };
        assert_eq!(transition(&downloading, VoiceModelEvent::Ask), downloading);
        assert_eq!(
            transition(&downloading, VoiceModelEvent::Finish),
            downloading
        );
    }

    #[test]
    fn classify_needs_both_files_non_empty() {
        assert_eq!(
            classify(Some(MODEL_BYTES), Some(300_000)),
            ModelInstall::Installed {
                model_bytes: MODEL_BYTES,
                tokens_bytes: 300_000,
            }
        );
        assert_eq!(classify(None, None), ModelInstall::Missing);
        // 只下了一半、或有一个是空文件，都算没装好
        assert!(matches!(
            classify(Some(MODEL_BYTES), None),
            ModelInstall::Incomplete { .. }
        ));
        assert!(matches!(
            classify(None, Some(300_000)),
            ModelInstall::Incomplete { .. }
        ));
        assert!(matches!(
            classify(Some(0), Some(300_000)),
            ModelInstall::Incomplete { .. }
        ));
    }

    #[test]
    fn model_dir_override_wins_and_default_uses_user_models() {
        let user = UserDirs::at(PathBuf::from("/data/qingjian"));
        let mut config = VoiceConfig::default();
        assert_eq!(
            model_dir(&config, Some(&user)),
            Some(user.models().join("sensevoice"))
        );
        assert_eq!(model_dir(&config, None), None);
        config.model_dir = "  D:/models/sensevoice  ".to_owned();
        assert_eq!(
            model_dir(&config, None),
            Some(PathBuf::from("D:/models/sensevoice"))
        );
    }

    #[test]
    fn verify_sha256_distinguishes_unconfigured_from_mismatch() {
        assert_eq!(verify_sha256("abc", ""), Err(FailReason::NotConfigured));
        assert_eq!(verify_sha256("ABC", "abc"), Ok(()));
        assert_eq!(verify_sha256("abc", "def"), Err(FailReason::Checksum));
    }

    #[test]
    fn source_is_not_configured_yet() {
        // 托管定下来填了 SOURCE 之后这条要跟着改：那时确认下载应真下
        assert!(!source_configured());
    }
}
