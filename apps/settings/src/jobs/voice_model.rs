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
        // 取消点在事务提交之后：文件已整组装好，Finish 是事实，
        // 界面报 Done 而不是与磁盘不一致的 Cancelled（B09）。
        // 取消点在提交之前 worker 会报 Fail(cancelled)，仍停 Cancelled。
        (State::Cancelled, Event::Finish) => State::Done,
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
/// 事务口径与识别方共用 `qingjian_platform::voice_model_install`：
/// 未提交 journal 在场时整组可能新旧混搭，哪怕两个文件都非空
/// 也只报 Incomplete；已提交只剩清理残局时新整组完整，报
/// Installed，与下载完成 Done 一致（提交后清理失败不翻脸）。
/// IO 错误不当不存在：文件 / 目录读不了报 Incomplete，
/// 不报 Missing 诱导重下覆盖（B09）。metadata 与事务
/// 状态在同一把读取共享锁内快照，不拼跨时刻状态。
pub fn install_state(dir: &Path) -> ModelInstall {
    use qingjian_platform::voice_model_install::try_read_guard;
    // 文件 metadata 与事务状态必须在同一把读取共享锁内
    // 快照：分开查时安装方可在两次查询之间整组换文件，
    // 拼出「旧大小 + 新事务状态」的假 Installed。拿不到
    // 守卫分两种：目录不存在是 Missing（还没下过）；
    // 安装方正持独占锁整组安装是 Incomplete（装好与否
    // 此刻无从确知，不报 Installed 也不报 Missing 诱导
    // 重下）。守卫 IO 错误同样 Incomplete。只读合法手动
    // 模型须已有锁文件（只读句柄共享锁）才报 Installed；
    // 只读目录且无锁文件时守卫报权限错误、这里报
    // Incomplete，无锁守卫已撤（见 voice_model_install）。
    let guard = match try_read_guard(dir) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            return match dir.metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => ModelInstall::Missing,
                _ => ModelInstall::Incomplete {
                    model_bytes: None,
                    tokens_bytes: None,
                },
            };
        }
        Err(_) => {
            return ModelInstall::Incomplete {
                model_bytes: None,
                tokens_bytes: None,
            };
        }
    };
    // Ok(None) 是明确不存在，Err 是读不了，两者不能混。
    let size = |name: &str| -> Result<Option<u64>, std::io::Error> {
        match std::fs::metadata(dir.join(name)) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    };
    let (model, tokens) = (size(MODEL_FILE), size(TOKENS_FILE));
    let consistent = qingjian_platform::voice_model_install::model_set_consistent(dir);
    // 快照查完才释放守卫：metadata 与事务状态同一时刻。
    drop(guard);
    match (model, tokens, consistent) {
        (Ok(model), Ok(tokens), Ok(true)) => classify(model, tokens),
        (model, tokens, _) => ModelInstall::Incomplete {
            model_bytes: model.ok().flatten(),
            tokens_bytes: tokens.ok().flatten(),
        },
    }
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
        let spawned = std::thread::Builder::new().spawn(move || {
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
        });
        match spawned {
            Ok(worker) => self.worker = Some(worker),
            // 线程都起不来：如实失败，别 panic 把状态卡在 busy 挡住重试。
            Err(error) => self.apply(VoiceModelEvent::Fail(FailReason::Io(error.to_string()))),
        }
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
    match state.lock() {
        Ok(mut current) => {
            *current = transition(&current, event);
            true
        }
        // 锁中毒说明状态格已被 panic 污染：没真进状态机，不叫醒、不谎报。
        Err(_) => false,
    }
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

/// 安装事务 journal 名前缀：改任何正式文件之前先落 journal，
/// 逐个记下本趟要装的文件与它原先有没有旧文件（`had_old`）。
/// 没有 journal 就分不清「新装的文件」与「还没轮到备份的旧文件」，
/// 断电后整组回滚会漏删新装的那个、留下新旧混搭 / 半套。
const JOURNAL_PREFIX: &str = qingjian_platform::voice_model_install::JOURNAL_PREFIX;

/// 安装事务提交标记名前缀：整组新文件都就位后先落标记、再删
/// 备份。备份被占用删不掉（Server 正开着旧模型）时标记留着，
/// 下趟恢复认标记清备份、保留新文件，不误恢复旧文件。
/// 标记 / journal / 备份都带同一事务后缀（进程号 + 事务号），
/// 恢复只认同后缀的一组：别趟的残留标记不许替本趟未提交的
/// 备份做主（全局认标记会把后来未提交事务的备份误删、留混搭）。
const COMMIT_MARKER_PREFIX: &str = qingjian_platform::voice_model_install::COMMIT_MARKER_PREFIX;

fn commit_marker(dir: &Path, txn: u64) -> PathBuf {
    dir.join(format!(
        "{COMMIT_MARKER_PREFIX}{}-{txn}",
        std::process::id()
    ))
}

fn journal_path(dir: &Path, txn: u64) -> PathBuf {
    dir.join(format!("{JOURNAL_PREFIX}{}-{txn}", std::process::id()))
}

/// 本趟事务号：趟次号只在单个 job 内递增，进程重启 / 换 job
/// 会重用；再混入时刻与进程号，残留 journal / 标记的后缀
/// 不会跟新一趟撞上被误认。
fn unique_txn(generation: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ generation.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (u64::from(std::process::id()) << 32)
}

fn io_fail(error: std::io::Error) -> FailReason {
    FailReason::Io(error.to_string())
}

/// 删文件并确认真没了：不存在算成功，删不掉（被占用等）报错。
/// 恢复阶段靠它决定能不能继续——删不掉还往下走、把标记先删了，
/// 下趟就会把已提交的新文件误恢复成旧文件。
fn remove_confirmed(path: &Path) -> Result<(), FailReason> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // 删失败但复查明确不存在（竞态下已被清掉）算成功；
        // 复查本身读不了是 IO 错误，不当不存在放行（B09）。
        Err(error) => match path.symlink_metadata() {
            Err(check) if check.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(io_fail(error)),
        },
    }
}

/// 解析 journal 内容：每行 `<文件名> <0|1>`（原先有没有旧文件）。
/// 文件名只认 [`FILES`] 里的两个，别的（写坏 / 被篡改的路径）
/// 一律报错停下，绝不拿 journal 里的路径去删任意文件。
fn parse_journal(text: &str) -> Result<Vec<(&'static str, bool)>, FailReason> {
    let mut entries: Vec<(&'static str, bool)> = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(had_old), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(FailReason::Io(format!(
                "corrupt model journal line: {line}"
            )));
        };
        let Some(file) = FILES.iter().find(|file| file.name == name) else {
            return Err(FailReason::Io(format!(
                "model journal names unknown file: {name}"
            )));
        };
        if entries.iter().any(|(seen, _)| *seen == file.name) {
            return Err(FailReason::Io(format!(
                "model journal repeats file: {name}"
            )));
        }
        if had_old != "0" && had_old != "1" {
            return Err(FailReason::Io(format!(
                "corrupt model journal flag: {line}"
            )));
        }
        entries.push((file.name, had_old == "1"));
    }
    if entries.is_empty() {
        return Err(FailReason::Io("empty model journal".to_owned()));
    }
    Ok(entries)
}

/// 上趟崩溃 / 断电留下的残局（持锁时调，没有别人在下）。
/// 任一步清不掉就报错中止本趟下载、残局原样留着下趟再恢复，
/// 绝不带着没恢复完的残局继续装（会把两趟的备份 / 标记搅在一起）：
/// - 有 journal + 同后缀提交标记：事务已提交，保留新文件，
///   只清同后缀备份、journal、标记（先 journal 后标记，
///   中途崩了也不会把已提交误判成未提交）；
/// - 有 journal 无标记：事务没走完，整组回滚——有备份的恢复旧文件，
///   原先没有旧文件的位置删掉已装的新文件，还没备份到的旧文件原地不动；
/// - 无 journal 的旧残局（升级前版本）：标记只清同后缀备份，
///   其余 `.old-*` / 旧版共用名 `.old` 备份按未提交整组恢复
///   （不按修改时间猜新旧：同刻度 / 时钟回拨都会猜错，
///   宁可整组回退旧套下趟重下，也不误删未提交备份留混搭）；
/// - `.part-*` / 旧版 `.part` 半成品直接清掉（清不掉无害，名字带事务号不撞）。
fn recover_leftovers(dir: &Path) -> Result<(), FailReason> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        // 目录明确不存在才算没残局；读不了报错中止，
        // 不当不存在带着未知残局继续下载（B09）。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_fail(error)),
    };
    // (路径, 后缀, 修改时间)
    let mut journals: Vec<(PathBuf, String, std::time::SystemTime)> = Vec::new();
    let mut markers: Vec<(PathBuf, String, std::time::SystemTime)> = Vec::new();
    // (备份路径, 正式位置, 修改时间)
    let mut backups: Vec<(PathBuf, PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries {
        // 条目读不了报错中止，不跳过当不存在（B09）：
        // 跳过的可能正是 journal，带着它继续会搅混两趟事务。
        let entry = entry.map_err(io_fail)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if let Some(suffix) = name.strip_prefix(JOURNAL_PREFIX) {
            journals.push((entry.path(), suffix.to_owned(), modified));
            continue;
        }
        if let Some(suffix) = name.strip_prefix(COMMIT_MARKER_PREFIX) {
            markers.push((entry.path(), suffix.to_owned(), modified));
            continue;
        }
        for file in &FILES {
            let dest = dir.join(file.name);
            if name.starts_with(&format!("{}.part-", file.name))
                || name == format!("{}.part", file.name)
            {
                let _ = std::fs::remove_file(entry.path());
            } else if name.starts_with(&format!("{}.old-", file.name))
                || entry.path() == dest.with_extension("old")
            {
                backups.push((entry.path(), dest, modified));
            }
        }
    }
    journals.sort_by_key(|(_, _, modified)| *modified);
    for (journal, suffix, _) in &journals {
        let committed = markers.iter().any(|(_, seen, _)| seen == suffix);
        let text = std::fs::read_to_string(journal).map_err(io_fail)?;
        for (name, had_old) in parse_journal(&text)? {
            let dest = dir.join(name);
            let backup = dir.join(format!("{name}.old-{suffix}"));
            if committed {
                remove_confirmed(&backup)?;
            } else if had_old {
                match backup.symlink_metadata() {
                    Ok(_) => {
                        remove_confirmed(&dest)?;
                        std::fs::rename(&backup, &dest).map_err(io_fail)?;
                    }
                    // 无备份：还没轮到备份、或上次恢复已恢复好，旧文件原地不动。
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    // 备份在不在都读不了：报错留 journal 下趟再恢复，
                    // 不当无备份放行（B09）。
                    Err(error) => return Err(io_fail(error)),
                }
            } else {
                // 原先没这个文件：正式位置上有什么都是本趟装的半套，删掉。
                remove_confirmed(&backup)?;
                remove_confirmed(&dest)?;
            }
            backups.retain(|(path, _, _)| *path != backup);
        }
        // 先删 journal 再删标记：标记还在时崩溃仍按已提交恢复；
        // 反过来 journal 独留会被误判未提交、删掉刚装好的文件。
        remove_confirmed(journal)?;
        if let Some((marker, _, _)) = markers.iter().find(|(_, seen, _)| seen == suffix) {
            remove_confirmed(marker)?;
        }
        markers.retain(|(_, seen, _)| seen != suffix);
    }
    // 无 journal 的标记（旧版本残留）：只清同后缀备份，别的备份不归它管。
    for (marker, suffix, _) in &markers {
        for file in &FILES {
            let backup = dir.join(format!("{}.old-{suffix}", file.name));
            remove_confirmed(&backup)?;
            backups.retain(|(path, _, _)| *path != backup);
        }
        remove_confirmed(marker)?;
    }
    // 剩下的无主备份：未提交残局整组恢复（每位置留最新一份）。
    for file in &FILES {
        let dest = dir.join(file.name);
        let mut mine: Vec<&(PathBuf, PathBuf, std::time::SystemTime)> = backups
            .iter()
            .filter(|(_, seen, _)| *seen == dest)
            .collect();
        mine.sort_by_key(|(_, _, modified)| *modified);
        let Some((newest, _, _)) = mine.pop() else {
            continue;
        };
        // 先删陈旧备份再恢复：恢复完才删、删不掉，下趟会把陈旧的盖回来。
        for (stale, _, _) in &mine {
            remove_confirmed(stale)?;
        }
        remove_confirmed(&dest)?;
        std::fs::rename(newest, &dest).map_err(io_fail)?;
    }
    Ok(())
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
    // 恢复残局会动正式文件：与识别方共用安装独占锁，
    // 等正在加载的识别器读完旧整组再恢复（B09 跨进程同步）。
    // 下载阶段只写 .part，不持独占锁，旧模型照常可用；
    // 整组安装时 install_all 再拿独占锁。
    {
        let _install_guard = qingjian_platform::voice_model_install::write_guard(
            dir,
            std::time::Duration::from_secs(30),
        )
        .map_err(io_fail)?;
        recover_leftovers(dir)?;
    }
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
            // 下载失败 / 取消也要清本趟半成品：它还没进 staged，
            // 只靠 staged 清理会漏掉当前这个，240 MB 半文件一直躺着。
            if let Err(error) = qingjian_download::download_verified(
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
            ) {
                let _ = std::fs::remove_file(&part);
                return Err(map_download_error(error));
            }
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
        install_all(&staged, unique_txn(generation))
    })();
    if result.is_err() {
        for (part, _) in &staged {
            let _ = std::fs::remove_file(part);
        }
    }
    result
}

/// 整组安装事务：先落 journal（记每个位置原先有没有旧文件），
/// 再把旧文件挪到本趟备份名、逐个把新文件改名就位；任一步失败
/// 整组回滚（删已装新文件、恢复全部旧文件），不留「第一个已换、
/// 第二个还是旧的」。全就位后落提交标记再删备份 / journal / 标记，
/// 删不掉就整组留着给下趟恢复按已提交清理。
/// 回滚没走完时 journal 留着，下趟 [`recover_leftovers`]接着回滚；
/// 断电停在中途（有 journal 无标记）同理整组恢复旧状态，
/// 包括删掉原先不存在、已装一半的新文件。
fn install_all(staged: &[(PathBuf, PathBuf)], txn: u64) -> Result<(), FailReason> {
    if staged.is_empty() {
        return Ok(());
    }
    let dir = staged[0]
        .1
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // 整组事务期间持与识别方共用的安装独占锁：识别方查
    // 完整性 + 加载期间持共享锁，这里等它读完旧整组再换，
    // 换的期间识别方拿不到共享锁、当未装好，不读混搭（B09）。
    let _install_guard = qingjian_platform::voice_model_install::write_guard(
        &dir,
        std::time::Duration::from_secs(30),
    )
    .map_err(io_fail)?;
    // 旧文件在不在必须确知：读不了报错中止，不当没有旧文件
    // 写进 journal（回滚会误删原有文件，B09）。
    let mut had_old: Vec<bool> = Vec::with_capacity(staged.len());
    for (_, dest) in staged {
        match dest.symlink_metadata() {
            Ok(_) => had_old.push(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => had_old.push(false),
            Err(error) => return Err(io_fail(error)),
        }
    }
    // journal 先落盘再动正式文件：写不进去就整趟中止，什么都没改。
    let journal = journal_path(&dir, txn);
    let mut text = String::new();
    for ((_, dest), had) in staged.iter().zip(&had_old) {
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        text.push_str(&format!("{name} {}\n", u8::from(*had)));
    }
    let journaled = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&journal)
        .and_then(|mut file| {
            use std::io::Write;
            file.write_all(text.as_bytes())?;
            file.sync_all()
        });
    if let Err(error) = journaled {
        // 只删自己刚建的 journal；同名已存在是别趟残局，不许动它。
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(&journal);
        }
        return Err(io_fail(error));
    }
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new(); // (备份, 正式位置)
    let mut installed: Vec<&PathBuf> = Vec::new(); // 已就位的新文件位置
    // 回滚只删已就位的新文件、恢复已备份的旧文件；
    // 还没轮到备份的旧文件原地不动。返回是否整组回滚干净：
    // 没干净就留 journal 给下趟恢复接着回滚。
    let rollback = |backups: &[(PathBuf, PathBuf)], installed: &[&PathBuf]| -> bool {
        let mut clean = true;
        for dest in installed {
            if remove_confirmed(dest).is_err() {
                clean = false;
            }
        }
        for (backup, dest) in backups {
            if std::fs::rename(backup, dest).is_err() {
                clean = false;
            }
        }
        clean
    };
    let abort = |backups: &[(PathBuf, PathBuf)],
                 installed: &[&PathBuf],
                 error: std::io::Error|
     -> FailReason {
        if rollback(backups, installed) {
            let _ = std::fs::remove_file(&journal);
        }
        io_fail(error)
    };
    for ((_, dest), had) in staged.iter().zip(&had_old) {
        if *had {
            let name = dest.file_name().unwrap_or_default().to_string_lossy();
            let backup = dest.with_file_name(scratch_name(&name, "old", txn));
            if let Err(error) = std::fs::rename(dest, &backup) {
                return Err(abort(&backups, &installed, error));
            }
            backups.push((backup, dest.clone()));
        }
    }
    for (part, dest) in staged {
        if let Err(error) = std::fs::rename(part, dest) {
            return Err(abort(&backups, &installed, error));
        }
        installed.push(dest);
    }
    // 提交点：标记落盘后事务算提交，之后崩溃 / 备份删不掉
    // 都保留新文件。标记写不进去就整组回滚，不留无标记的
    // 「新文件 + 备份」让下趟误恢复旧文件。fresh install
    // （无旧文件、无备份）也要标记：否则 journal 独留会被
    // 下趟误判未提交、删掉刚装好的整套。
    let marker = commit_marker(&dir, txn);
    let marked = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .and_then(|file| file.sync_all());
    if let Err(error) = marked {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(&marker);
        }
        return Err(abort(&backups, &installed, error));
    }
    let mut all_removed = true;
    for (backup, _) in &backups {
        if remove_confirmed(backup).is_err() {
            all_removed = false;
        }
    }
    if all_removed {
        // 先 journal 后标记（理由同 recover_leftovers）；
        // 删不掉就留着，下趟恢复按已提交清理，不影响已装好的文件。
        if remove_confirmed(&journal).is_ok() {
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
        // 取消之后线程迟到的进度、失败不能把状态改回去
        for event in [
            VoiceModelEvent::Progress {
                done: 20,
                total: 100,
            },
            VoiceModelEvent::Fail(FailReason::Network("late".to_owned())),
        ] {
            assert_eq!(transition(&cancelled, event), VoiceModelState::Cancelled);
        }
        // 但 Finish 只在整组事务提交后回报：已装好就报 Done，
        // 不与磁盘状态不一致。
        assert_eq!(
            transition(&cancelled, VoiceModelEvent::Finish),
            VoiceModelState::Done
        );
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
            .filter(|name| {
                name.contains(".old-")
                    || name.contains(".part-")
                    || name.contains("journal-")
                    || name.contains("committed-")
            })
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
        recover_leftovers(&dir).unwrap();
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
        recover_leftovers(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"new-model");
        assert_eq!(std::fs::read(dir.join(TOKENS_FILE)).unwrap(), b"new-tokens");
        assert!(!dir.join(scratch_name(MODEL_FILE, "old", 7)).exists());
        assert!(!commit_marker(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_journal_without_old_set_removes_half_installed_new_set() {
        let dir = scratch_dir("recover-journal-fresh");
        // 全新安装断电在第一个文件就位后：无备份、无标记，
        // 靠 journal 的 had_old=0 删掉半套，不留只有 model 的残局。
        std::fs::write(
            journal_path(&dir, 7),
            format!("{MODEL_FILE} 0\n{TOKENS_FILE} 0\n"),
        )
        .unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(scratch_name(TOKENS_FILE, "part", 7)), b"half").unwrap();
        recover_leftovers(&dir).unwrap();
        assert!(!dir.join(MODEL_FILE).exists());
        assert!(!dir.join(TOKENS_FILE).exists());
        assert!(!journal_path(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_journal_mixed_had_old_restores_and_removes() {
        let dir = scratch_dir("recover-journal-mixed");
        // model 原先有旧文件、tokens 原先没有，两新文件都已就位未提交：
        // model 恢复旧的，tokens 整删，不留新旧混搭。
        std::fs::write(
            journal_path(&dir, 7),
            format!("{MODEL_FILE} 1\n{TOKENS_FILE} 0\n"),
        )
        .unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(scratch_name(MODEL_FILE, "old", 7)), b"old-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE), b"new-tokens").unwrap();
        recover_leftovers(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"old-model");
        assert!(!dir.join(TOKENS_FILE).exists());
        assert!(!journal_path(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_committed_journal_keeps_new_set_and_cleans_all() {
        let dir = scratch_dir("recover-journal-committed");
        std::fs::write(
            journal_path(&dir, 7),
            format!("{MODEL_FILE} 1\n{TOKENS_FILE} 0\n"),
        )
        .unwrap();
        std::fs::write(commit_marker(&dir, 7), b"").unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE), b"new-tokens").unwrap();
        std::fs::write(dir.join(scratch_name(MODEL_FILE, "old", 7)), b"old-model").unwrap();
        recover_leftovers(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"new-model");
        assert_eq!(std::fs::read(dir.join(TOKENS_FILE)).unwrap(), b"new-tokens");
        assert!(!dir.join(scratch_name(MODEL_FILE, "old", 7)).exists());
        assert!(!journal_path(&dir, 7).exists());
        assert!(!commit_marker(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_marker_does_not_claim_later_uncommitted_backup() {
        let dir = scratch_dir("recover-stale-marker");
        // 上一趟已提交、标记没删掉；后来一趟未提交留了备份。
        // 标记只认同后缀备份，后来这份必须恢复，不能被误删留混搭。
        std::fs::write(commit_marker(&dir, 7), b"").unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"half-new-model").unwrap();
        std::fs::write(dir.join(scratch_name(MODEL_FILE, "old", 8)), b"old-model").unwrap();
        recover_leftovers(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"old-model");
        assert!(!commit_marker(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_committed_backup_stuck_keeps_marker_and_errors() {
        let dir = scratch_dir("recover-committed-stuck");
        // 备份删不掉（非空目录占名模拟被占用）：报错中止，
        // 标记与 journal 必须留着，下趟仍按已提交恢复，
        // 不能先删标记让下趟把新文件误恢复成旧的。
        std::fs::write(
            journal_path(&dir, 7),
            format!("{MODEL_FILE} 1\n{TOKENS_FILE} 1\n"),
        )
        .unwrap();
        std::fs::write(commit_marker(&dir, 7), b"").unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE), b"new-tokens").unwrap();
        let stuck = dir.join(scratch_name(MODEL_FILE, "old", 7));
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("occupant"), b"x").unwrap();
        assert!(recover_leftovers(&dir).is_err());
        assert!(journal_path(&dir, 7).exists());
        assert!(commit_marker(&dir, 7).exists());
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"new-model");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_uncommitted_restore_stuck_keeps_journal_and_errors() {
        let dir = scratch_dir("recover-uncommitted-stuck");
        // 正式位置被非空目录占住删不掉：恢复中止报错，
        // journal 与备份留着下趟再恢复，不带着残局继续下载。
        std::fs::write(
            journal_path(&dir, 7),
            format!("{MODEL_FILE} 1\n{TOKENS_FILE} 1\n"),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(MODEL_FILE)).unwrap();
        std::fs::write(dir.join(MODEL_FILE).join("occupant"), b"x").unwrap();
        std::fs::write(dir.join(scratch_name(MODEL_FILE, "old", 7)), b"old-model").unwrap();
        assert!(recover_leftovers(&dir).is_err());
        assert!(journal_path(&dir, 7).exists());
        assert!(dir.join(scratch_name(MODEL_FILE, "old", 7)).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recover_rejects_journal_naming_unknown_file() {
        let dir = scratch_dir("recover-journal-traversal");
        // journal 被写坏 / 篡改指向目录外：报错停下，绝不按它删文件。
        std::fs::write(journal_path(&dir, 7), "../evil 0\n").unwrap();
        std::fs::write(dir.join(MODEL_FILE), b"keep").unwrap();
        assert!(recover_leftovers(&dir).is_err());
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"keep");
        assert!(journal_path(&dir, 7).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_all_fresh_set_success_leaves_no_journal_or_marker() {
        let dir = scratch_dir("install-fresh-ok");
        let mut staged = Vec::new();
        for file in &FILES {
            let part = dir.join(scratch_name(file.name, "part", 1));
            std::fs::write(&part, b"new").unwrap();
            staged.push((part, dir.join(file.name)));
        }
        install_all(&staged, 1).unwrap();
        for file in &FILES {
            assert_eq!(std::fs::read(dir.join(file.name)).unwrap(), b"new");
        }
        assert!(!journal_path(&dir, 1).exists());
        assert!(!commit_marker(&dir, 1).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_all_fresh_set_failure_leaves_no_half_set_or_journal() {
        let dir = scratch_dir("install-fresh-fail");
        // 全新安装第二个临时文件缺失：回滚删第一个新文件，
        // 回滚干净后 journal 一并清掉，不留残局。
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
        assert!(!journal_path(&dir, 1).exists());
        assert!(!commit_marker(&dir, 1).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_state_reports_incomplete_during_transaction() {
        let dir = scratch_dir("install-state-txn");
        std::fs::write(dir.join(MODEL_FILE), b"new-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE), b"new-tokens").unwrap();
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Installed { .. }
        ));
        // 未提交 journal 在：哪怕两文件都在也只报未装好，读者不认混搭。
        std::fs::write(journal_path(&dir, 7), b"").unwrap();
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Incomplete { .. }
        ));
        // 同后缀提交标记落下（已提交、清理失败残局）：新整组
        // 完整，报 Installed 与下载 Done 一致，不翻脸 Incomplete。
        std::fs::write(commit_marker(&dir, 7), b"").unwrap();
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Installed { .. }
        ));
        // journal 清掉只剩标记：仍是已提交待清理，报 Installed。
        std::fs::remove_file(journal_path(&dir, 7)).unwrap();
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Installed { .. }
        ));
        std::fs::remove_dir_all(&dir).unwrap();

        // 目录读不了（路径是普通文件）报 Incomplete，
        // 不当 Missing 诱导重下覆盖。
        let dir = scratch_dir("install-state-io");
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert!(matches!(
            install_state(&file),
            ModelInstall::Incomplete { .. }
        ));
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
        recover_leftovers(&dir).unwrap();
        assert!(!dir.join(format!("{MODEL_FILE}.part")).exists());
        assert_eq!(std::fs::read(dir.join(MODEL_FILE)).unwrap(), b"old-model");
        assert_eq!(std::fs::read(dir.join(TOKENS_FILE)).unwrap(), b"old-tokens");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn install_state_snapshot_missing_locked_and_readonly_manual() {
        // 目录不存在：Missing（还没下过），不报 Incomplete。
        let dir = scratch_dir("install-state-snapshot");
        assert_eq!(
            install_state(&dir.join("no-such-dir")),
            ModelInstall::Missing
        );

        // 只读合法手动模型（文件只读、无 journal）：Installed。
        std::fs::write(dir.join(MODEL_FILE), b"manual-model").unwrap();
        std::fs::write(dir.join(TOKENS_FILE), b"manual-tokens").unwrap();
        for name in [MODEL_FILE, TOKENS_FILE] {
            let path = dir.join(name);
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Installed { .. }
        ));

        // 安装方持独占锁整组安装期间：快照拿不到守卫，
        // 报 Incomplete 不报 Installed（metadata 与事务
        // 状态不在同一锁内拼凑）；锁释放后恢复 Installed。
        let guard =
            qingjian_platform::voice_model_install::write_guard(&dir, std::time::Duration::ZERO)
                .expect("write guard");
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Incomplete { .. }
        ));
        drop(guard);
        assert!(matches!(
            install_state(&dir),
            ModelInstall::Installed { .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// B09 真实固定源下载（约 240 MB，联网）：默认忽略，
    /// 只在 model-download workflow / 手动 `--ignored` 时跑。
    /// 走生产 `download()` 全程（固定 revision、字节数 +
    /// SHA256 边下边核对、整组事务安装），不是只验 URL。
    /// 目录由 `QINGYAN_MODEL_DOWNLOAD_DIR` 指定时不删，
    /// 供下一步识别器加载测试共用同一份下载产物。
    #[test]
    #[ignore = "联网从固定源下载约 240 MB 模型（B09）"]
    fn real_pinned_model_download_installs_verified_set() {
        let (dir, keep) = match std::env::var_os("QINGYAN_MODEL_DOWNLOAD_DIR") {
            Some(dir) => (PathBuf::from(dir), true),
            None => (scratch_dir("real-download"), false),
        };
        std::fs::create_dir_all(&dir).unwrap();
        // 前提是空目录首装：已有文件会被 file_matches 跳过，
        // 那样测的就不是真实传输，必须当场失败而不是假绿。
        for file in &FILES {
            assert!(
                !dir.join(file.name).exists(),
                "real-download test needs a fresh dir, {} already exists",
                file.name
            );
        }
        let cancel = AtomicBool::new(false);
        download(&dir, &cancel, 1, &|_| {}).expect("real pinned model download");
        for file in &FILES {
            let path = dir.join(file.name);
            assert_eq!(std::fs::metadata(&path).unwrap().len(), file.bytes);
            assert!(
                qingjian_download::file_matches(&path, file.bytes, file.sha256),
                "{} sha256 mismatch after install",
                file.name
            );
        }
        assert_eq!(
            install_state(&dir),
            ModelInstall::Installed {
                model_bytes: MODEL_BYTES,
                tokens_bytes: TOKENS_BYTES,
            }
        );
        // 事务残局不许留：.part / 备份 / journal / 提交标记；
        // 两个锁文件按设计留着（见 lock_dir / INSTALL_LOCK_FILE）。
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".part-")
                    && !name.contains(".old-")
                    && !name.contains(".journal-")
                    && !name.contains(".committed-"),
                "leftover transaction file: {name}"
            );
        }
        if !keep {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
