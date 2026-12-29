//! 离线语音模型安装事务的共享一致性保护（B09）。
//!
//! 设置页下载 / 安装模型与 Server 侧离线识别加载是两个进程、
//! 同一个模型目录。只在设置页 `install_state` 检查 journal
//! 挡不住识别方：它可能在整组文件新旧之间读到混搭，或在
//! journal 还在时把半套当装好。本模块是两边共用的唯一口径：
//!
//! - 事务标记：安装方改任何正式文件之前先落 journal，整组
//!   就位后落同后缀提交标记，再清备份 / journal / 标记。
//!   journal 无同后缀标记 = 未提交（整组可能新旧混搭），
//!   读取方一律当未装好；journal + 同后缀标记、或只有标记
//!   = 已提交、只剩清理残局，新整组完整可用，界面 Done 与
//!   读取方「可用」一致，不因清理失败报 Incomplete。
//! - 跨进程同步：安装方在恢复残局 / 整组安装期间持独占锁，
//!   读取方在查完整性 + 加载识别器期间持共享锁。共享锁在手
//!   时安装方进不了事务，独占锁在手时读取方拿不到共享锁
//!   直接当未装好——不存在「查完到加载之间被换文件」的
//!   TOCTOU 窗口。下载阶段（写 `.part` 临时文件）不持独占
//!   锁，旧模型在下载期间照常可用。
//! - IO 错误不当不存在：目录读不了、条目读不了都向上报错，
//!   只有明确 `NotFound` 才算「没有」。权限 / 占用类错误
//!   被当成「没装」会诱导重下覆盖、或把混搭当完整。

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// 安装事务 journal 名前缀（后缀是事务标识，见设置页安装方）。
pub const JOURNAL_PREFIX: &str = ".qingjian-voice-model.journal-";

/// 安装事务提交标记名前缀（后缀与同趟 journal 相同）。
pub const COMMIT_MARKER_PREFIX: &str = ".qingjian-voice-model.committed-";

/// 安装 / 读取同步锁文件名。锁随文件句柄释放（进程崩溃也
/// 释放），锁文件本身留着不删，免得删 / 建竞态让两边都
/// 以为拿到锁。
pub const INSTALL_LOCK_FILE: &str = ".qingjian-voice-model.install.lock";

/// 模型目录的事务状态，读取方与设置页共用同一判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTransactionState {
    /// 没有 journal / 标记残留：目录是稳定状态
    /// （装好、没装、或手动装的合法模型都走这条）。
    Clear,
    /// 事务已提交、只剩备份 / journal / 标记待清理：
    /// 新整组完整，读取方可用，界面报 Done 不报 Incomplete。
    CommittedCleanupPending,
    /// 有 journal 没同后缀提交标记：事务未走完，整组可能
    /// 新旧混搭或半套，读取方一律当未装好，等恢复整组回滚。
    Uncommitted,
}

/// 查模型目录事务状态。目录不存在是 `Clear`（还没下过）；
/// 目录存在但读不了、条目读不了向上报错，不当不存在。
pub fn transaction_state(dir: &Path) -> io::Result<ModelTransactionState> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ModelTransactionState::Clear);
        }
        Err(error) => return Err(error),
    };
    let mut journals: HashSet<String> = HashSet::new();
    let mut markers: HashSet<String> = HashSet::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(suffix) = name.strip_prefix(JOURNAL_PREFIX) {
            journals.insert(suffix.to_owned());
        } else if let Some(suffix) = name.strip_prefix(COMMIT_MARKER_PREFIX) {
            markers.insert(suffix.to_owned());
        }
    }
    if journals.iter().any(|suffix| !markers.contains(suffix)) {
        return Ok(ModelTransactionState::Uncommitted);
    }
    if journals.is_empty() && markers.is_empty() {
        Ok(ModelTransactionState::Clear)
    } else {
        Ok(ModelTransactionState::CommittedCleanupPending)
    }
}

/// 整组文件现在能不能当完整同一版本读：未提交事务为假，
/// 已提交待清理与无残留为真。IO 错误向上报，不当不存在。
pub fn model_set_consistent(dir: &Path) -> io::Result<bool> {
    Ok(transaction_state(dir)? != ModelTransactionState::Uncommitted)
}

/// 打开锁文件。目录不存在返回 `Ok(None)`（没有模型可读，
/// 调用方当未装好，绝不给空守卫：空守卫在手时安装方随后
/// 建目录、拿独占锁整组安装，读取方却以为自己持着共享锁
/// 继续加载，混搭窗口就这么开的）。
///
/// 只读合法手动模型兼容：模型目录只读（手动拷入后设只读、
/// 只读共享等）时锁文件建不了 / 写打开不了。先退到只读
/// 打开已有锁文件拿共享锁（与安装方独占锁仍互斥）；锁
/// 文件也不存在且目录确实写不进时，本用户下的安装方同样
/// 建不了 journal / 锁文件、进不了事务，才允许无锁读取
/// （`Ok(Some(None))`，与缺目录的空守卫严格区分：这里
/// 目录存在且已证写不进，安装方无法在读取期间新建事务）。
fn open_lock_file(dir: &Path) -> io::Result<Option<Option<File>>> {
    let lock_path = dir.join(INSTALL_LOCK_FILE);
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(file) => Ok(Some(Some(file))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // 锁文件建不了且报 NotFound：多半目录不存在。
            // 目录真不存在当未装好；目录在却建不了锁文件是
            // IO 错误向上报，不当不存在、更不给空守卫。
            match dir.metadata() {
                Err(meta) if meta.kind() == io::ErrorKind::NotFound => Ok(None),
                Ok(_) => Err(error),
                Err(meta) => Err(meta),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            match std::fs::File::open(&lock_path) {
                // 锁文件在但写打开不了（文件只读等）：只读
                // 句柄照样能拿共享锁，与独占锁互斥不变。
                // 锁路径不是普通文件（被目录占位等）是错误
                // 状态，向上报，不走只读兼容。
                Ok(file) if file.metadata().is_ok_and(|meta| meta.is_file()) => {
                    Ok(Some(Some(file)))
                }
                Ok(_) => Err(error),
                // 锁文件不存在、目录写不进：只读手动模型，
                // 本用户安装方进不了事务，允许无锁读取。
                Err(open) if open.kind() == io::ErrorKind::NotFound => Ok(Some(None)),
                Err(open) => Err(open),
            }
        }
        Err(error) => Err(error),
    }
}

/// 读取方守卫：持共享锁期间安装方进不了整组事务。
/// 查完整性与加载识别器必须在同一守卫内做完。
/// `_file` 为 `None` 只出现在已证目录写不进的只读手动
/// 模型（见 `open_lock_file`）；缺目录永远拿不到守卫。
#[derive(Debug)]
pub struct ModelInstallReadGuard {
    _file: Option<File>,
}

impl Drop for ModelInstallReadGuard {
    fn drop(&mut self) {
        // 共享锁随 _file 句柄关闭释放。
    }
}

/// 试拿读取共享锁。目录不存在、或安装方正持独占锁时
/// 返回 `Ok(None)`（当未装好，不等、不读混搭，更不通过
/// 空守卫加载）；IO 错误向上报。
pub fn try_read_guard(dir: &Path) -> io::Result<Option<ModelInstallReadGuard>> {
    let Some(file) = open_lock_file(dir)? else {
        return Ok(None);
    };
    let Some(file) = file else {
        // 只读目录、无锁文件：已证本用户安装方进不了事务。
        return Ok(Some(ModelInstallReadGuard { _file: None }));
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(ModelInstallReadGuard { _file: Some(file) })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// 安装方守卫：持独占锁期间读取方拿不到共享锁。
#[derive(Debug)]
pub struct ModelInstallWriteGuard {
    _file: File,
}

impl Drop for ModelInstallWriteGuard {
    fn drop(&mut self) {
        // 独占锁随 _file 句柄关闭释放。
    }
}

/// 拿安装独占锁，最多等 `timeout`（读取方加载识别器要
/// 数秒，安装等它加载完再换整组，不抢、不失败重试下载）。
/// 超时报 `WouldBlock`，调用方整趟失败、旧整组原样保留。
pub fn write_guard(dir: &Path, timeout: Duration) -> io::Result<ModelInstallWriteGuard> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(INSTALL_LOCK_FILE))?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(ModelInstallWriteGuard { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "qingjian-voice-model-install-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn transaction_state_distinguishes_uncommitted_from_committed_cleanup() {
        let dir = scratch_dir("state");
        // 手动装的合法模型（无 journal / 标记）：稳定状态。
        std::fs::write(dir.join("model.int8.onnx"), b"model").unwrap();
        std::fs::write(dir.join("tokens.txt"), b"tokens").unwrap();
        assert_eq!(
            transaction_state(&dir).unwrap(),
            ModelTransactionState::Clear
        );
        assert!(model_set_consistent(&dir).unwrap());

        // 未提交 journal：整组可能混搭，不可用。
        std::fs::write(dir.join(format!("{JOURNAL_PREFIX}7")), b"x 1\n").unwrap();
        assert_eq!(
            transaction_state(&dir).unwrap(),
            ModelTransactionState::Uncommitted
        );
        assert!(!model_set_consistent(&dir).unwrap());

        // 同后缀提交标记落下：已提交、只剩清理，新整组可用
        // （提交后清理失败时 Done 与可用一致，不报 Incomplete）。
        std::fs::write(dir.join(format!("{COMMIT_MARKER_PREFIX}7")), b"").unwrap();
        assert_eq!(
            transaction_state(&dir).unwrap(),
            ModelTransactionState::CommittedCleanupPending
        );
        assert!(model_set_consistent(&dir).unwrap());

        // 别趟的标记不替本趟 journal 做主。
        std::fs::write(dir.join(format!("{JOURNAL_PREFIX}8")), b"x 1\n").unwrap();
        assert_eq!(
            transaction_state(&dir).unwrap(),
            ModelTransactionState::Uncommitted
        );
        std::fs::remove_file(dir.join(format!("{JOURNAL_PREFIX}8"))).unwrap();

        // journal 清掉只剩标记：仍是已提交待清理。
        std::fs::remove_file(dir.join(format!("{JOURNAL_PREFIX}7"))).unwrap();
        assert_eq!(
            transaction_state(&dir).unwrap(),
            ModelTransactionState::CommittedCleanupPending
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transaction_state_missing_dir_is_clear_but_io_error_is_not_missing() {
        let dir = scratch_dir("io");
        let missing = dir.join("no-such-dir");
        assert_eq!(
            transaction_state(&missing).unwrap(),
            ModelTransactionState::Clear
        );
        // 路径是普通文件不是目录：读目录报错向上抛，
        // 绝不当成「目录不存在 = 没装」。
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert!(transaction_state(&file).is_err());
        assert!(model_set_consistent(&file).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_and_write_guards_exclude_each_other() {
        let dir = scratch_dir("guards");
        // 两个读取守卫可共存（多个识别加载 / 状态查询）。
        let read_a = try_read_guard(&dir).unwrap().expect("first read guard");
        let read_b = try_read_guard(&dir).unwrap().expect("second read guard");
        // 读取守卫在手，安装独占锁拿不到（短超时当场失败）。
        assert_eq!(
            write_guard(&dir, Duration::ZERO).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(read_a);
        drop(read_b);

        // 安装独占锁在手，读取方拿不到共享锁（当未装好，不读混搭）。
        let write = write_guard(&dir, Duration::ZERO).expect("write guard");
        assert!(try_read_guard(&dir).unwrap().is_none());
        drop(write);
        assert!(try_read_guard(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跨进程持锁子进程入口：父测试以环境变量指定目录重跑
    /// 本用例，子进程持安装独占锁并写就绪文件后等被杀。
    /// 无环境变量时是普通用例的父进程侧。
    #[test]
    fn write_guard_blocks_reader_in_another_process() {
        const DIR_ENV: &str = "QINGJIAN_TEST_MODEL_LOCK_DIR";
        if let Ok(dir) = std::env::var(DIR_ENV) {
            let dir = PathBuf::from(dir);
            let _guard = write_guard(&dir, Duration::from_secs(5)).expect("child write guard");
            std::fs::write(dir.join("child-ready"), b"ready").unwrap();
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        let dir = scratch_dir("cross-process");
        let exe = std::env::current_exe().expect("test exe");
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "voice_model_install::tests::write_guard_blocks_reader_in_another_process",
                "--nocapture",
            ])
            .env(DIR_ENV, &dir)
            .spawn()
            .expect("spawn lock holder");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !dir.join("child-ready").exists() {
            assert!(
                Instant::now() < deadline,
                "lock holder child did not become ready"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        // 另一进程持独占锁：本进程读取方拿不到共享锁。
        assert!(
            try_read_guard(&dir).unwrap().is_none(),
            "reader must not enter while another process installs"
        );
        child.kill().expect("kill lock holder");
        let _ = child.wait();
        // 持锁进程退出后锁释放，读取方恢复。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if try_read_guard(&dir).unwrap().is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "lock not released after child exit"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn read_guard_missing_dir_is_none_not_empty_guard() {
        let dir = scratch_dir("missing-guard");
        let missing = dir.join("no-such-dir");
        // 缺目录直接当未装好：绝不给空守卫（旧逻辑空守卫
        // 在手，安装方随后建目录整组安装，读取方还以为
        // 持着共享锁继续加载，混搭窗口就这么开的）。
        assert!(try_read_guard(&missing).unwrap().is_none());
        // 安装方随后建目录并持独占锁：读取方仍拿不到，
        // 不存在「先拿到空守卫、后被安装绕过」的路径。
        std::fs::create_dir_all(&missing).unwrap();
        let write = write_guard(&missing, Duration::ZERO).expect("write guard");
        assert!(try_read_guard(&missing).unwrap().is_none());
        drop(write);
        assert!(try_read_guard(&missing).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_guard_readonly_manual_model_stays_readable() {
        // 只读合法手动模型：模型文件只读、目录可写时锁
        // 文件照常建，守卫与互斥不变。
        let dir = scratch_dir("readonly-files");
        std::fs::write(dir.join("model.int8.onnx"), b"model").unwrap();
        std::fs::write(dir.join("tokens.txt"), b"tokens").unwrap();
        for name in ["model.int8.onnx", "tokens.txt"] {
            let mut perms = std::fs::metadata(dir.join(name)).unwrap().permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(dir.join(name), perms).unwrap();
        }
        let read = try_read_guard(&dir).unwrap().expect("read guard");
        assert_eq!(
            write_guard(&dir, Duration::ZERO).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(read);
        // 锁文件本身只读：退到只读句柄拿共享锁，仍互斥。
        let lock = dir.join(INSTALL_LOCK_FILE);
        let mut perms = std::fs::metadata(&lock).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&lock, perms).unwrap();
        assert!(try_read_guard(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_guard_readonly_dir_without_lock_file_is_readable() {
        use std::os::unix::fs::PermissionsExt;
        // 目录只读、锁文件不存在的手动模型：本用户安装方
        // 同样建不了 journal / 锁文件、进不了事务，读取
        // 守卫放行（与缺目录空守卫严格区分）。
        let dir = scratch_dir("readonly-dir");
        std::fs::write(dir.join("model.int8.onnx"), b"model").unwrap();
        std::fs::write(dir.join("tokens.txt"), b"tokens").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let guard = try_read_guard(&dir);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(guard.unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
