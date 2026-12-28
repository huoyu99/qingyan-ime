//! 语音页的后台活：离线模型（SenseVoice）装没装、下载这一趟走到哪一步。
//!
//! 模型不随包分发，用户在语音页确认后才下（约 240 MB，
//! FunASR Model License v1.1，确认态里写明署名）。源是 sherpa-onnx
//! 作者的 Hugging Face 仓库固定 revision（见 [`FILES`]），官方源
//! 不通时试镜像，两个文件都按写死的字节数与 SHA256 核对，
//! 校验通过才原子改名装进模型目录；已有正确文件不重下，
//! 下载失败不碰已有文件。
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

/// 词表文件大小（字节）。
pub const TOKENS_BYTES: u64 = 315_894;

/// 下载总字节数（两个文件之和），进度总量的分母。
pub const DOWNLOAD_BYTES: u64 = MODEL_BYTES + TOKENS_BYTES;

/// 离线模型在 `UserDirs::models()` 下的子目录名，与 Server 侧一致。
const MODEL_SUBDIR: &str = "sensevoice";

/// 一个待下载文件的规格：名字、字节数、SHA256。源仓库固定
/// revision，不跟 `main` 漂移；哈希与 sherpa-onnx 官方导出一致。
struct ModelFile {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const FILES: [ModelFile; 2] = [
    ModelFile {
        name: MODEL_FILE,
        bytes: MODEL_BYTES,
        sha256: "c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51",
    },
    ModelFile {
        name: TOKENS_FILE,
        bytes: TOKENS_BYTES,
        sha256: "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc",
    },
];

/// 下载地址：官方 Hugging Face 在前，镜像在后（哈希核对兜底）。
fn file_urls(name: &str) -> Vec<String> {
    const REPO: &str = "csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/2365baeacb507f821a0c8120fcee3d484dba7a07";
    vec![
        format!("https://huggingface.co/{REPO}/{name}"),
        format!("https://hf-mirror.com/{REPO}/{name}"),
    ]
}

/// 下载源配好了没有。规格写死，恒为真；保留这个入口供状态机
/// 与界面沿用「未配置当场失败」的分支。
pub fn source_configured() -> bool {
    FILES
        .iter()
        .all(|file| file.bytes > 0 && file.sha256.len() == 64)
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
    pub fn busy(&self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Verifying)
    }
}

/// 下载失败的原因，界面按它翻成人话。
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

/// 核对 SHA256：期望值为空是「下载源未配置」，对不上作废。
/// 生产路径的实际核对在传输层（qingjian-download 的
/// download_verified 边下边算、file_matches 复查已有文件），
/// 本函数只留作判定语义的单测锚点，故 cfg(test)。
#[cfg(test)]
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
        if self.state().busy() {
            return;
        }
        self.apply(VoiceModelEvent::Ask);
    }

    /// 确认态点「下载」：源没配好当场失败；配好了起下载线程，进度与结果经
    /// 共享状态回来、叫醒窗口（同 `cloud_test` 的模式）。`dir` 是模型目录，
    /// 拿不到就报 [`FailReason::NoDataDir`]。
    pub fn confirm(&mut self, dir: Option<PathBuf>, waker: Option<Waker>) {
        // 只在确认态开新的一趟：忙时重复确认不许再起下载线程
        // （状态机本身会忽略，但线程 spawn 不走状态机）。
        if self.state().busy() || self.state() != VoiceModelState::Confirming {
            return;
        }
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

/// 真正的下载：两个文件依次下到同目录临时名（`.part`），传输层
/// 边下边核对字节数与 SHA256，两个都核对过才报 `Verify` 并原子
/// 改名安装。已有正确文件（手动装好的）跳过不重下；任一文件
/// 失败 / 取消清掉临时文件，已有正式文件原样保留。
fn download(
    dir: &Path,
    cancel: &AtomicBool,
    report: &dyn Fn(VoiceModelEvent),
) -> Result<(), FailReason> {
    std::fs::create_dir_all(dir).map_err(|error| FailReason::Io(error.to_string()))?;
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut done_before = 0u64;
    let result = (|| -> Result<(), FailReason> {
        for file in &FILES {
            let dest = dir.join(file.name);
            if qingjian_download::file_matches(&dest, file.bytes, file.sha256) {
                done_before += file.bytes;
                report(VoiceModelEvent::Progress {
                    done: done_before,
                    total: DOWNLOAD_BYTES,
                });
                continue;
            }
            let part = dir.join(format!("{}.part", file.name));
            let base = done_before;
            qingjian_download::download_verified(
                &file_urls(file.name),
                &part,
                file.bytes,
                file.sha256,
                cancel,
                &|done, _total| {
                    report(VoiceModelEvent::Progress {
                        done: base + done,
                        total: DOWNLOAD_BYTES,
                    });
                },
            )
            .map_err(map_download_error)?;
            staged.push((part, dest));
            done_before += file.bytes;
        }
        report(VoiceModelEvent::Verify);
        for (part, dest) in &staged {
            install_part(part, dest)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for (part, _) in &staged {
            let _ = std::fs::remove_file(part);
        }
    }
    result
}

/// 把核对过的临时文件改名到正式位置。Windows 上目标已存在时
/// `rename` 会失败：先把旧文件挪到 `.old`，新文件就位后删旧的；
/// 改名失败把旧文件挪回来，已有模型不丢。
fn install_part(part: &Path, dest: &Path) -> Result<(), FailReason> {
    if std::fs::rename(part, dest).is_ok() {
        return Ok(());
    }
    let old = dest.with_extension("old");
    let _ = std::fs::remove_file(&old);
    let moved_old = dest.exists() && std::fs::rename(dest, &old).is_ok();
    match std::fs::rename(part, dest) {
        Ok(()) => {
            let _ = std::fs::remove_file(&old);
            Ok(())
        }
        Err(error) => {
            if moved_old {
                let _ = std::fs::rename(&old, dest);
            }
            Err(FailReason::Io(error.to_string()))
        }
    }
}

fn map_download_error(error: qingjian_download::DownloadError) -> FailReason {
    use qingjian_download::DownloadError as E;
    match error {
        E::BadChecksum { .. } | E::BadArchive => FailReason::Checksum,
        E::Cancelled => FailReason::Network("cancelled".to_owned()),
        E::CantWrite(detail) | E::CantCreateDir(detail) | E::CantInstall(detail) => {
            FailReason::Io(detail)
        }
        other => FailReason::Network(other.to_string()),
    }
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
    fn source_is_configured_with_pinned_files() {
        assert!(source_configured());
        assert_eq!(DOWNLOAD_BYTES, MODEL_BYTES + TOKENS_BYTES);
        for file in &FILES {
            assert_eq!(file.sha256.len(), 64);
            let urls = file_urls(file.name);
            assert!(urls[0].starts_with("https://huggingface.co/csukuangfj/"));
            assert!(urls[0].ends_with(file.name));
            // 固定 revision，不跟 main 漂移
            assert!(!urls[0].contains("/resolve/main/"));
        }
    }

    #[test]
    fn install_part_replaces_existing_and_keeps_old_on_failure() {
        let dir = std::env::temp_dir().join("qingjian-voice-model-install-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(MODEL_FILE);
        let part = dir.join(format!("{MODEL_FILE}.part"));
        std::fs::write(&dest, b"old").unwrap();
        std::fs::write(&part, b"new").unwrap();
        install_part(&part, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert!(!part.exists());
        // 临时文件不存在时安装失败，已有文件原样保留
        assert!(install_part(&part, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
