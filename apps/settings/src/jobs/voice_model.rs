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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
///
/// 每趟一个独立 generation 与取消 token：取消后旧线程没清理退出
/// 之前不许开新趟（`ask`/`confirm` 直接忽略），旧线程迟到的进度 /
/// 失败也因 generation 对不上进不了状态机，不会污染新趟。
pub struct VoiceModelJob {
    state: Arc<Mutex<VoiceModelState>>,

    /// 当前这一趟的取消 token，每趟新建，绝不重置复用：
    /// 重置会让还没退出的旧线程误以为取消被撤销。
    cancel: Arc<AtomicBool>,

    /// 当前趟次号，下载线程报事件前核对。
    generation: Arc<AtomicU64>,

    /// 下载线程把手：没退出就不开新趟。
    worker: Option<std::thread::JoinHandle<()>>,

    /// 上次 `take_changed` 报过的状态，用来判断要不要重画。
    seen: VoiceModelState,
}

impl Default for VoiceModelJob {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(VoiceModelState::Idle)),
            cancel: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            worker: None,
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

    /// 旧下载线程还没清理退出（取消后常见）：这时不开新趟，
    /// 免得两趟共用临时文件并发写删。退出了顺手收掉把手。
    fn worker_running(&mut self) -> bool {
        match &self.worker {
            Some(handle) if !handle.is_finished() => true,
            Some(_) => {
                self.worker = None;
                false
            }
            None => false,
        }
    }

    /// 点「下载模型」：进确认态。旧线程未退出时忽略，
    /// 界面停在「已取消」，等它退出后再点重试才生效。
    pub fn ask(&mut self) {
        if self.state().busy() || self.worker_running() {
            return;
        }
        self.apply(VoiceModelEvent::Ask);
    }

    /// 确认态点「下载」：源没配好当场失败；配好了起下载线程，进度与结果经
    /// 共享状态回来、叫醒窗口（同 `cloud_test` 的模式）。`dir` 是模型目录，
    /// 拿不到就报 [`FailReason::NoDataDir`]。
    pub fn confirm(&mut self, dir: Option<PathBuf>, waker: Option<Waker>) {
        self.confirm_with(dir, waker, download);
    }

    /// [`Self::confirm`] 的可测接缝：生产传 [`download`]，单测传假
    /// worker，验取消后快速重试的隔离，不碰网络。
    fn confirm_with<F>(&mut self, dir: Option<PathBuf>, waker: Option<Waker>, work: F)
    where
        F: FnOnce(&Path, &AtomicBool, u64, &dyn Fn(VoiceModelEvent)) -> Result<(), FailReason>
            + Send
            + 'static,
    {
        // 只在确认态开新的一趟：忙时重复确认、旧线程未清理退出时
        // 都不许再起下载线程（状态机本身会忽略，但线程 spawn 不走状态机）。
        if self.state().busy()
            || self.state() != VoiceModelState::Confirming
            || self.worker_running()
        {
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
        // 每趟独立 generation 与取消 token，旧 token 永远保持已取消。
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::clone(&self.state);
        let current_generation = Arc::clone(&self.generation);
        let cancel = Arc::clone(&self.cancel);
        self.worker = Some(std::thread::spawn(move || {
            let report = |event: VoiceModelEvent| {
                if apply_report(&state, &current_generation, generation, event)
                    && let Some(waker) = &waker
                {
                    waker.wake();
                }
            };
            // worker panic 也要回报失败：不然状态卡在 busy，
            // ask / confirm 永远被挡，重试无门。
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(&dir, &cancel, generation, &report)
            }));
            match result {
                Ok(Ok(())) => report(VoiceModelEvent::Finish),
                Ok(Err(reason)) => report(VoiceModelEvent::Fail(reason)),
                Err(_) => report(VoiceModelEvent::Fail(FailReason::Io(
                    "download worker panicked".to_owned(),
                ))),
            }
        }));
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

/// 下载线程回报事件进状态机：趟次号对不上的是旧趟迟到回报，
/// 直接丢弃、不叫醒窗口。返回是否真的进了状态机。
fn apply_report(
    state: &Mutex<VoiceModelState>,
    current_generation: &AtomicU64,
    generation: u64,
    event: VoiceModelEvent,
) -> bool {
    if current_generation.load(Ordering::SeqCst) != generation {
        return false;
    }
    if let Ok(mut current) = state.lock() {
        *current = transition(&current, event);
    }
    true
}

fn cancelled() -> FailReason {
    FailReason::Network("cancelled".to_owned())
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), FailReason> {
    if cancel.load(Ordering::SeqCst) {
        Err(cancelled())
    } else {
        Ok(())
    }
}

/// 本趟临时 / 备份名：带进程号与趟次号，旧趟、别的设置实例
/// 都不会撞名并发写删同一文件。
fn scratch_name(name: &str, kind: &str, generation: u64) -> String {
    format!("{name}.{kind}-{}-{generation}", std::process::id())
}

/// 模型目录的跨实例锁：两个设置实例同时下同一目录时后到者
/// 直接失败，不并发写。锁随文件句柄释放（进程崩溃也释放），
/// 锁文件本身留着不删，免得删 / 建竞态让两边都以为拿到锁。
struct DirLock {
    _file: std::fs::File,
}

fn lock_dir(dir: &Path) -> Result<DirLock, FailReason> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".qingjian-voice-model.lock"))
        .map_err(|error| FailReason::Io(error.to_string()))?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => {
            FailReason::Io("another settings instance is downloading the model".to_owned())
        }
        std::fs::TryLockError::Error(error) => FailReason::Io(error.to_string()),
    })?;
    Ok(DirLock { _file: file })
}

/// 安装事务提交标记名前缀：整组新文件都就位后先落标记、再删
/// 备份。备份被占用删不掉（Server 正开着旧模型）时标记留着，
/// 下趟恢复认标记清备份、保留新文件，不误恢复旧文件。
const COMMIT_MARKER_PREFIX: &str = ".qingjian-voice-model.committed-";

fn commit_marker(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!(
        "{COMMIT_MARKER_PREFIX}{}-{generation}",
        std::process::id()
    ))
}

/// 上趟崩溃 / 断电留下的残局（持锁时调，没有别人在下）：
/// - 有提交标记：事务已提交，保留正式位置的新文件，
///   只清备份、半成品与标记；
/// - 无标记但有 `.old-*` 备份：事务没走完，整组旧文件恢复，
///   宁可丢掉已装一半的新文件，也不留新旧混搭的一套；
/// - `.part-*` 半成品直接清掉；
/// - 旧版共用名 `.part` / `.old`（`with_extension` 产物）同理，
///   升级上来残留的也一并处理。
fn recover_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut committed = false;
    let mut markers: Vec<PathBuf> = Vec::new();
    // 同一正式位置可能有多份备份（多趟残留）：留修改时间最新的一份恢复。
    let mut backups: Vec<(PathBuf, PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(COMMIT_MARKER_PREFIX) {
            committed = true;
            markers.push(entry.path());
            continue;
        }
        for file in &FILES {
            let dest = dir.join(file.name);
            let legacy_old = dest.with_extension("old");
            if name.starts_with(&format!("{}.part-", file.name))
                || name == format!("{}.part", file.name)
            {
                let _ = std::fs::remove_file(entry.path());
            } else if name.starts_with(&format!("{}.old-", file.name)) || entry.path() == legacy_old
            {
                let modified = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                backups.push((entry.path(), dest, modified));
            }
        }
    }
    if committed {
        for (backup, _, _) in &backups {
            let _ = std::fs::remove_file(backup);
        }
    } else {
        for file in &FILES {
            let dest = dir.join(file.name);
            let mut mine: Vec<&(PathBuf, PathBuf, std::time::SystemTime)> =
                backups.iter().filter(|(_, d, _)| *d == dest).collect();
            mine.sort_by_key(|(_, _, modified)| *modified);
            if let Some((newest, _, _)) = mine.pop() {
                let _ = std::fs::remove_file(&dest);
                let _ = std::fs::rename(newest, &dest);
                for (stale, _, _) in mine {
                    let _ = std::fs::remove_file(stale);
                }
            }
        }
    }
    for marker in markers {
        let _ = std::fs::remove_file(marker);
    }
}

/// 真正的下载：持同目录锁，两个文件依次下到本趟专属临时名，
/// 传输层边下边核对字节数与 SHA256，两个都核对过才报 `Verify`
/// 并整组事务安装。已有正确文件（手动装好的）跳过不重下；
/// 取消在每文件前、下载返回后、安装开始前都查；任一失败清掉
/// 本趟临时文件，已有正式文件整组原样保留。
fn download(
    dir: &Path,
    cancel: &AtomicBool,
    generation: u64,
    report: &dyn Fn(VoiceModelEvent),
) -> Result<(), FailReason> {
    std::fs::create_dir_all(dir).map_err(|error| FailReason::Io(error.to_string()))?;
    let _lock = lock_dir(dir)?;
    recover_leftovers(dir);
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut done_before = 0u64;
    let result = (|| -> Result<(), FailReason> {
        for file in &FILES {
            check_cancel(cancel)?;
            let dest = dir.join(file.name);
            if qingjian_download::file_matches(&dest, file.bytes, file.sha256) {
                done_before += file.bytes;
                report(VoiceModelEvent::Progress {
                    done: done_before,
                    total: DOWNLOAD_BYTES,
                });
                continue;
            }
            let part = dir.join(scratch_name(file.name, "part", generation));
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
            // 最后一块之后才点的取消也算数：不进安装。
            check_cancel(cancel).inspect_err(|_| {
                let _ = std::fs::remove_file(&part);
            })?;
            staged.push((part, dest));
            done_before += file.bytes;
        }
        report(VoiceModelEvent::Verify);
        // 安装边界再查一次取消；事务一旦开始就走完（纯改名，很快），
        // 中途取消只会把整组留在新旧之间。
        check_cancel(cancel)?;
        install_all(&staged, generation)
    })();
    if result.is_err() {
        for (part, _) in &staged {
            let _ = std::fs::remove_file(part);
        }
    }
    result
}

/// 整组安装事务：先把所有旧文件挪到本趟备份名，再逐个把新文件
/// 改名就位；任一步失败整组回滚（删已装新文件、恢复全部旧文件），
/// 不留「第一个已换、第二个还是旧的」。全就位后先落提交标记再删
/// 备份，备份删不掉就留标记给下趟恢复清理。
/// 断电停在中途（无标记）靠下趟 [`recover_leftovers`] 整组恢复旧文件。
fn install_all(staged: &[(PathBuf, PathBuf)], generation: u64) -> Result<(), FailReason> {
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new(); // (备份, 正式位置)
    let mut installed: Vec<&PathBuf> = Vec::new(); // 已就位的新文件位置
    // 回滚只删已就位的新文件、恢复已备份的旧文件；
    // 还没轮到备份的旧文件原地不动。
    let rollback = |backups: &[(PathBuf, PathBuf)], installed: &[&PathBuf]| {
        for dest in installed {
            let _ = std::fs::remove_file(dest);
        }
        for (backup, dest) in backups {
            let _ = std::fs::rename(backup, dest);
        }
    };
    for (_, dest) in staged {
        if dest.exists() {
            let name = dest.file_name().unwrap_or_default().to_string_lossy();
            let backup = dest.with_file_name(scratch_name(&name, "old", generation));
            if let Err(error) = std::fs::rename(dest, &backup) {
                rollback(&backups, &installed);
                return Err(FailReason::Io(error.to_string()));
            }
            backups.push((backup, dest.clone()));
        }
    }
    for (part, dest) in staged {
        if let Err(error) = std::fs::rename(part, dest) {
            rollback(&backups, &installed);
            return Err(FailReason::Io(error.to_string()));
        }
        installed.push(dest);
    }
    if !backups.is_empty() {
        // 提交点：标记落盘后事务算提交，之后崩溃 / 备份删不掉
        // 都保留新文件。标记写不进去就整组回滚，不留无标记的
        // 「新文件 + 备份」让下趟误恢复旧文件。
        let dir = backups[0].1.parent().unwrap_or_else(|| Path::new("."));
        let marker = commit_marker(dir, generation);
        let marked = std::fs::File::create(&marker).and_then(|file| file.sync_all());
        if let Err(error) = marked {
            rollback(&backups, &installed);
            return Err(FailReason::Io(error.to_string()));
        }
        let mut all_removed = true;
        for (backup, _) in &backups {
            if std::fs::remove_file(backup).is_err() && backup.exists() {
                all_removed = false;
            }
        }
        if all_removed {
            let _ = std::fs::remove_file(&marker);
        }
    }
    Ok(())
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

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qingjian-voice-model-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_all_replaces_whole_set_and_cleans_backups() {
        let dir = scratch_dir("install-ok");
        let mut staged = Vec::new();
        for file in &FILES {
            std::fs::write(dir.join(file.name), b"old").unwrap();
            let part = dir.join(scratch_name(file.name, "part", 1));
            std::fs::write(&part, b"new").unwrap();
            staged.push((part, dir.join(file.name)));
        }
        install_all(&staged, 1).unwrap();
        for file in &FILES {
            assert_eq!(std::fs::read(dir.join(file.name)).unwrap(), b"new");
        }
        // 备份与临时文件都不留
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".old-") || name.contains(".part-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_all_second_rename_failure_restores_whole_old_set() {
        let dir = scratch_dir("install-rollback");
        let mut staged = Vec::new();
        for (index, file) in FILES.iter().enumerate() {
            std::fs::write(dir.join(file.name), format!("old-{index}")).unwrap();
            let part = dir.join(scratch_name(file.name, "part", 1));
            if index == 0 {
                std::fs::write(&part, b"new-0").unwrap();
            }
            // 第二个临时文件不存在：第二次改名必失败
            staged.push((part, dir.join(file.name)));
        }
        assert!(install_all(&staged, 1).is_err());
        // 第一个已装的新文件被撤下，整组旧文件原样保留
        for (index, file) in FILES.iter().enumerate() {
            assert_eq!(
                std::fs::read(dir.join(file.name)).unwrap(),
                format!("old-{index}").as_bytes()
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_leftovers_restores_old_set_and_clears_parts() {
        let dir = scratch_dir("recover");
        // 模拟断电在安装中途：第一个已换新、第二个还没装，备份都在
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(scratch_name(MODEL_FILE, "old", 7)), b"old-model").unwrap();
        std::fs::write(dir.join(scratch_name(TOKENS_FILE, "old", 7)), b"old-tokens").unwrap();
        std::fs::write(dir.join(scratch_name(TOKENS_FILE, "part", 7)), b"half").unwrap();
        recover_leftovers(&dir);
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"old-model");
        assert_eq!(std::fs::read(dir.join(TOKENS_FILE)).unwrap(), b"old-tokens");
        assert!(!dir.join(scratch_name(TOKENS_FILE, "part", 7)).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dir_lock_blocks_second_instance() {
        let dir = scratch_dir("lock");
        let first = lock_dir(&dir).unwrap();
        assert!(lock_dir(&dir).is_err());
        drop(first);
        assert!(lock_dir(&dir).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ask_waits_for_cancelled_worker_to_exit() {
        let mut job = VoiceModelJob::default();
        job.apply(VoiceModelEvent::Ask);
        job.apply(VoiceModelEvent::Confirm { configured: true });
        job.cancel();
        assert_eq!(job.state(), VoiceModelState::Cancelled);
        // 旧线程还没退出：点重试不许开新趟
        job.worker = Some(std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }));
        job.ask();
        assert_eq!(job.state(), VoiceModelState::Cancelled);
        // 退出后重试正常进确认态
        job.worker.take().unwrap().join().unwrap();
        job.ask();
        assert_eq!(job.state(), VoiceModelState::Confirming);
    }

    #[test]
    fn cancel_check_at_install_boundary() {
        let cancel = AtomicBool::new(false);
        assert!(check_cancel(&cancel).is_ok());
        cancel.store(true, Ordering::SeqCst);
        assert!(check_cancel(&cancel).is_err());
    }

    #[test]
    fn stale_generation_report_is_dropped() {
        let state = Mutex::new(VoiceModelState::Downloading { done: 0, total: 0 });
        let current = AtomicU64::new(2);
        // 旧趟（generation 1）迟到的失败 / 进度进不了新趟状态机
        assert!(!apply_report(
            &state,
            &current,
            1,
            VoiceModelEvent::Fail(FailReason::Network("late".to_owned())),
        ));
        assert!(!apply_report(
            &state,
            &current,
            1,
            VoiceModelEvent::Progress { done: 9, total: 9 },
        ));
        assert_eq!(
            *state.lock().unwrap(),
            VoiceModelState::Downloading { done: 0, total: 0 }
        );
        // 本趟回报正常进
        assert!(apply_report(
            &state,
            &current,
            2,
            VoiceModelEvent::Progress { done: 3, total: 9 },
        ));
        assert_eq!(
            *state.lock().unwrap(),
            VoiceModelState::Downloading { done: 3, total: 9 }
        );
    }

    #[test]
    fn scratch_names_are_isolated_per_generation() {
        assert_ne!(
            scratch_name(MODEL_FILE, "part", 1),
            scratch_name(MODEL_FILE, "part", 2)
        );
        assert_ne!(
            scratch_name(MODEL_FILE, "part", 1),
            scratch_name(MODEL_FILE, "old", 1)
        );
        assert_ne!(
            scratch_name(MODEL_FILE, "part", 1),
            format!("{MODEL_FILE}.part")
        );
    }

    /// 快速重试：取消后旧 worker 还没清理退出时立刻点重试，
    /// ask / confirm 都不许开新趟、取消标志不许被重置；
    /// 旧 worker 退出后重试才开新趟，且新趟用独立 token / 趟次号，
    /// 旧 token 永远保持已取消。
    #[test]
    fn fast_retry_waits_for_old_worker_and_gets_fresh_token() {
        use std::sync::mpsc;
        let mut job = VoiceModelJob::default();
        job.ask();
        assert_eq!(job.state(), VoiceModelState::Confirming);
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        job.confirm_with(
            Some(PathBuf::from("/unused")),
            None,
            move |_, _cancel, generation, report| {
                assert_eq!(generation, 1);
                started_tx.send(()).unwrap();
                report(VoiceModelEvent::Progress { done: 1, total: 2 });
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                // 清理完才回报失败（取消的迟到回报）
                Err(FailReason::Network("cancelled".to_owned()))
            },
        );
        started_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let first_token = Arc::clone(&job.cancel);
        assert_eq!(job.generation.load(Ordering::SeqCst), 1);

        job.cancel();
        assert_eq!(job.state(), VoiceModelState::Cancelled);
        assert!(first_token.load(Ordering::SeqCst));
        // 旧 worker 还堵在清理里：快速重试不生效，也不重置取消
        job.ask();
        assert_eq!(job.state(), VoiceModelState::Cancelled);
        job.confirm_with(Some(PathBuf::from("/unused")), None, |_, _, _, _| Ok(()));
        assert_eq!(job.state(), VoiceModelState::Cancelled);
        assert!(first_token.load(Ordering::SeqCst));
        assert_eq!(job.generation.load(Ordering::SeqCst), 1);

        // 放行旧 worker，等它退出；迟到失败不改「已取消」
        release_tx.send(()).unwrap();
        job.worker.take().unwrap().join().unwrap();
        assert_eq!(job.state(), VoiceModelState::Cancelled);

        // 现在重试：新趟独立 generation 与 token，旧 token 仍取消
        job.ask();
        assert_eq!(job.state(), VoiceModelState::Confirming);
        job.confirm_with(
            Some(PathBuf::from("/unused")),
            None,
            |_, cancel, generation, report| {
                assert_eq!(generation, 2);
                assert!(!cancel.load(Ordering::SeqCst));
                report(VoiceModelEvent::Verify);
                Ok(())
            },
        );
        assert_eq!(job.generation.load(Ordering::SeqCst), 2);
        assert!(!job.cancel.load(Ordering::SeqCst));
        assert!(first_token.load(Ordering::SeqCst));
        assert!(!Arc::ptr_eq(&job.cancel, &first_token));
        job.worker.take().unwrap().join().unwrap();
        assert_eq!(job.state(), VoiceModelState::Done);
    }

    #[test]
    fn panicking_worker_reports_failure_and_allows_retry() {
        let mut job = VoiceModelJob::default();
        job.ask();
        job.confirm_with(Some(PathBuf::from("/unused")), None, |_, _, _, _| {
            panic!("boom");
        });
        job.worker.take().unwrap().join().unwrap();
        assert!(matches!(job.state(), VoiceModelState::Failed(_)));
        job.ask();
        assert_eq!(job.state(), VoiceModelState::Confirming);
    }

    #[test]
    fn install_all_backup_failure_restores_already_backed_up_file() {
        let dir = scratch_dir("install-backup-fail");
        let mut staged = Vec::new();
        for (index, file) in FILES.iter().enumerate() {
            std::fs::write(dir.join(file.name), format!("old-{index}")).unwrap();
            let part = dir.join(scratch_name(file.name, "part", 1));
            std::fs::write(&part, format!("new-{index}")).unwrap();
            staged.push((part, dir.join(file.name)));
        }
        // 第二个备份名被一个非空目录占住：备份改名必失败，
        // 此时第一个旧文件已经挪走，必须回滚恢复
        let blocker = dir.join(scratch_name(TOKENS_FILE, "old", 1));
        std::fs::create_dir_all(&blocker).unwrap();
        std::fs::write(blocker.join("occupant"), b"x").unwrap();
        assert!(install_all(&staged, 1).is_err());
        for (index, file) in FILES.iter().enumerate() {
            assert_eq!(
                std::fs::read(dir.join(file.name)).unwrap(),
                format!("old-{index}").as_bytes()
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_all_failure_without_old_set_leaves_no_half_set() {
        let dir = scratch_dir("install-no-old");
        // 全新安装、第二个临时文件缺失：第一个已装的新文件要撤下，
        // 不留只有 model 没有 tokens 的半套
        let part = dir.join(scratch_name(MODEL_FILE, "part", 1));
        std::fs::write(&part, b"new-model").unwrap();
        let staged = vec![
            (part, dir.join(MODEL_FILE)),
            (
                dir.join(scratch_name(TOKENS_FILE, "part", 1)),
                dir.join(TOKENS_FILE),
            ),
        ];
        assert!(install_all(&staged, 1).is_err());
        assert!(!dir.join(MODEL_FILE).exists());
        assert!(!dir.join(TOKENS_FILE).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_leftovers_with_commit_marker_keeps_new_set() {
        let dir = scratch_dir("recover-committed");
        // 事务已提交、备份没删掉：保留新文件，只清备份与标记
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE), b"new-tokens").unwrap();
        std::fs::write(dir.join(scratch_name(MODEL_FILE, "old", 7)), b"old-model").unwrap();
        std::fs::write(dir.join(scratch_name(TOKENS_FILE, "old", 7)), b"old-tokens").unwrap();
        std::fs::write(commit_marker(&dir, 7), b"").unwrap();
        recover_leftovers(&dir);
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"new-model");
        assert_eq!(std::fs::read(dir.join(TOKENS_FILE)).unwrap(), b"new-tokens");
        assert!(!dir.join(scratch_name(MODEL_FILE, "old", 7)).exists());
        assert!(!commit_marker(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_leftovers_cleans_legacy_shared_names() {
        let dir = scratch_dir("recover-legacy");
        // 旧版共用名残局：.part 半成品清掉，.old 备份整组恢复
        std::fs::write(dir.join(format!("{MODEL_FILE}.part")), b"half").unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(MODEL_FILE).with_extension("old"), b"old-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE).with_extension("old"), b"old-tokens").unwrap();
        recover_leftovers(&dir);
        assert!(!dir.join(format!("{MODEL_FILE}.part")).exists());
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"old-model");
        assert_eq!(std::fs::read(dir.join(TOKENS_FILE)).unwrap(), b"old-tokens");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
