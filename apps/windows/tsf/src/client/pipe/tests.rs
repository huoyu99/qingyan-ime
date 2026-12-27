//! 命名管道客户端的 Windows 回归测试：Server 端按生产参数建实例
//! （生产 SDDL、`PIPE_ACCESS_DUPLEX`、字节模式、`PIPE_WAIT`、64 KiB 缓冲，
//! 与 `qingjian-windows-server` 的 `ipc::pipe::create_instance` 一致），
//! 客户端按生产最小权限 [`CLIENT_ACCESS`] 连。旧 `PIPE_NOWAIT` 路径的诊断
//! 用例把返回码、两端模式与 Server 首读结果打进测试输出，区分
//! 「`SetNamedPipeHandleState` 因权限不足失败」与「模式切到实例级、
//! Server 空闲读被 232 断开」两种签名；修复用例走真实
//! [`EngineClient::open`]（`OpenSession`）+ 空闲后第二请求。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeHandleStateW, NAMED_PIPE_MODE, PIPE_NOWAIT,
    PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    SetNamedPipeHandleState,
};
use windows::core::{HRESULT, HSTRING};

use qingjian_platform::pipe::{CLIENT_ACCESS, CLIENT_QOS, UserSid, pipe_sddl};
use qingjian_platform::protocol::{FieldGrade, SessionId};
use qingjian_windows_server::{AssemblySpec, Router, RouterConfig, assembly, ipc};

use super::super::{DeadlineStream, EngineClient};
use super::{IO_TIMEOUT, connect};

/// 生产 Server 的管道缓冲大小（`ipc::pipe::BUFFER_SIZE`）。
const BUFFER_SIZE: u32 = 64 * 1024;

fn unique_name(tag: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        r"\\.\pipe\qingjian-pipe-test-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// 按生产参数建一个管道实例（名字唯一，免得与真 Server 或并行测试撞）。
fn production_instance(tag: &str) -> (String, File) {
    let me = UserSid::current().expect("current user sid");
    let name = unique_name(tag);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(pipe_sddl(&me).expect("pipe sddl")),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .expect("convert pipe sddl");
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let handle = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(name.as_str()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER_SIZE,
            BUFFER_SIZE,
            0,
            Some(&raw const attributes),
        )
    };
    assert!(!handle.is_invalid(), "create pipe instance failed");
    (name, unsafe { File::from_raw_handle(handle.0) })
}

/// 生产 Server 的等客户端：客户端抢先连上（`ERROR_PIPE_CONNECTED`）也算成功。
fn wait_client(server: &File) {
    if let Err(error) = unsafe { ConnectNamedPipe(HANDLE(server.as_raw_handle()), None) } {
        assert_eq!(
            error.code(),
            HRESULT::from_win32(ERROR_PIPE_CONNECTED.0),
            "ConnectNamedPipe failed: {error}"
        );
    }
}

fn pipe_state(handle: HANDLE) -> NAMED_PIPE_MODE {
    let mut state = NAMED_PIPE_MODE::default();
    let ok =
        unsafe { GetNamedPipeHandleStateW(handle, Some(&raw mut state), None, None, None, None) };
    assert!(
        ok.as_bool(),
        "GetNamedPipeHandleStateW failed: {}",
        io::Error::last_os_error()
    );
    state
}

fn sample_router() -> Router {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let engine = assembly::assemble(&AssemblySpec::new(root.join("assets/sample/dict.tsv")))
        .expect("assemble engine from sample data");
    Router::new(engine, RouterConfig::default())
}

/// 旧路径诊断：最小权限客户端调 `SetNamedPipeHandleState(PIPE_NOWAIT)`，
/// Server 端走真实 `ipc::serve` + `Router`。`SetState` 失败就记录 Win32
/// 原码（旧 `connect_default` 到此丢弃句柄）；若成功，必须真走旧
/// `EngineClient::open` + 空闲后第二请求与修复用例同权限对照，不能只
/// sleep 后断言没消息。无论签名是哪一种，旧路径都不能完成可用会话。
#[test]
fn legacy_nowait_path_cannot_open_a_session_with_production_access() {
    let (name, mut server_file) = production_instance("legacy");
    let (connected_tx, connected_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let state_before = pipe_state(HANDLE(server_file.as_raw_handle()));
        connected_tx
            .send(state_before)
            .expect("report server state");
        let mut router = sample_router();
        let outcome = ipc::serve(&mut server_file, &mut router).map_err(|e| e.to_string());
        (state_before, outcome)
    });

    // 旧 connect_default 的打开方式：最小权限、非重叠。
    let client = OpenOptions::new()
        .access_mode(CLIENT_ACCESS)
        .security_qos_flags(CLIENT_QOS)
        .share_mode(0)
        .open(&name)
        .expect("open pipe with CLIENT_ACCESS");
    let server_state_before = connected_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server connected");
    let client_state_before = pipe_state(HANDLE(client.as_raw_handle()));
    let mode = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    let set_result = unsafe {
        SetNamedPipeHandleState(
            HANDLE(client.as_raw_handle()),
            Some(&raw const mode),
            None,
            None,
        )
    };
    let set_error_code = set_result
        .as_ref()
        .err()
        .map(|error| error.code().0 & 0xffff);
    let client_state_after = pipe_state(HANDLE(client.as_raw_handle()));
    eprintln!(
        "legacy diagnostic: client_access={CLIENT_ACCESS:#x} \
         server_state_before={:#x} client_state_before={:#x} \
         set_named_pipe_handle_state={set_result:?} set_error_code={set_error_code:?} \
         client_state_after={:#x}",
        server_state_before.0, client_state_before.0, client_state_after.0
    );
    let legacy_usable = match set_result {
        // 旧 connect_default：调用失败即丢弃句柄，Server 只看到连接关闭。
        Err(_) => {
            drop(client);
            false
        }
        // 调用若成功：真走旧 EngineClient::open，空闲后第二请求同修复用例对照。
        Ok(()) => {
            match EngineClient::open(DeadlineStream::new(client, IO_TIMEOUT), SessionId(2), None) {
                Err(error) => {
                    eprintln!("legacy diagnostic: EngineClient::open failed: {error:?}");
                    false
                }
                Ok((mut legacy_client, _input)) => {
                    thread::sleep(Duration::from_millis(300));
                    let sync = legacy_client.sync_mode(true, FieldGrade::Ordinary, 1);
                    eprintln!("legacy diagnostic: idle second request: {sync:?}");
                    let usable = sync.is_ok();
                    if usable {
                        let _ = legacy_client.close();
                    }
                    usable
                }
            }
        }
    };
    let (server_state, outcome) = server.join().expect("server thread");
    eprintln!(
        "legacy diagnostic: server_state={:#x} server_serve_outcome={outcome:?} \
         legacy_usable={legacy_usable}",
        server_state.0
    );
    assert!(
        !legacy_usable,
        "legacy PIPE_NOWAIT path unexpectedly usable with production access"
    );
}

/// 修复回归：重叠客户端 + 真实 Server（`ipc::serve` + `Router`）开会话，
/// 空闲后第二请求仍通（Server 保持 `PIPE_WAIT`，不被客户端切成非阻塞）。
#[test]
fn overlapped_client_opens_session_and_survives_idle() {
    let (name, mut server_file) = production_instance("overlapped");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let state = pipe_state(HANDLE(server_file.as_raw_handle()));
        let mut router = sample_router();
        let outcome = ipc::serve(&mut server_file, &mut router).map_err(|e| e.to_string());
        (state, outcome)
    });

    let pipe = connect(&name).expect("overlapped connect with CLIENT_ACCESS");
    assert!(
        !pipe_state(HANDLE(pipe.as_raw_handle())).contains(PIPE_NOWAIT),
        "client must not switch the pipe to PIPE_NOWAIT"
    );
    let (mut client, _input) =
        EngineClient::open(DeadlineStream::new(pipe, IO_TIMEOUT), SessionId(1), None)
            .expect("OpenSession round-trip");

    // Server 此刻阻塞在首读之后的下一次读上；旧 NOWAIT 路径会在这里被 232 断开。
    thread::sleep(Duration::from_millis(300));
    client
        .sync_mode(true, FieldGrade::Ordinary, 1)
        .expect("second request after idle");
    client.close().expect("close session");

    let (server_state, outcome) = server.join().expect("server thread");
    assert!(
        !server_state.contains(PIPE_NOWAIT),
        "server end must stay PIPE_WAIT, state={:#x}",
        server_state.0
    );
    assert_eq!(outcome, Ok(()), "server serve loop must end cleanly");
}

/// 无数据不冻：Server 不回话时读在总截止内报超时，而不是无限等。
/// 20 个样本测 P95（截止 100ms），不只断言 <2s；取消后等操作结束保
/// 缓冲安全，所以不宣称严格总上限，只要求 P95 不远超截止。
#[test]
fn overlapped_read_times_out_when_server_is_silent() {
    let mut samples_ms: Vec<u128> = Vec::new();
    for _ in 0..20 {
        let (name, server_file) = production_instance("silent");
        let server = thread::spawn(move || {
            wait_client(&server_file);
            // 拿着连接不读不写，直到客户端断开后首读 EOF。
            let mut server_file = server_file;
            let mut byte = [0u8; 1];
            let _ = server_file.read(&mut byte);
        });
        let mut stream = DeadlineStream::new(
            connect(&name).expect("overlapped connect"),
            Duration::from_millis(100),
        );
        let started = Instant::now();
        let error = stream
            .read(&mut [0u8; 16])
            .expect_err("silent server must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        samples_ms.push(started.elapsed().as_millis());
        drop(stream);
        server.join().expect("server thread");
    }
    samples_ms.sort_unstable();
    // 最近秩 P95：ceil(0.95 * 20) = 第 19 个样本。
    let p95 = samples_ms[18];
    eprintln!("silent read timeout samples_ms={samples_ms:?} p95={p95}");
    assert!(
        p95 < 500,
        "silent read P95 {p95}ms far beyond 100ms deadline"
    );
    assert!(
        *samples_ms.last().expect("samples") < 2000,
        "silent read max beyond 2s: {samples_ms:?}"
    );
}

/// 写侧缓冲满：Server 不读时大写在截止内超时（部分传输后 would-block
/// 重试到截止、流毒化），断开后新连接仍能开会话（重连路径）。
#[test]
fn overlapped_write_times_out_when_buffer_full_then_reconnects() {
    let (name, server_file) = production_instance("write-full");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        // 不读，让 64 KiB 管道缓冲填满；客户端超时断开后再读到 EOF 退出。
        thread::sleep(Duration::from_millis(800));
        let mut server_file = server_file;
        let mut buf = [0u8; 8192];
        loop {
            match server_file.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    let mut stream = DeadlineStream::new(
        connect(&name).expect("overlapped connect"),
        Duration::from_millis(300),
    );
    let started = Instant::now();
    let error = stream
        .write_all(&vec![b'x'; 4 * 1024 * 1024])
        .expect_err("full pipe buffer must time out");
    eprintln!(
        "write-full diagnostic: error={error:?} elapsed={:?}",
        started.elapsed()
    );
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "write must respect the deadline, took {:?}",
        started.elapsed()
    );
    drop(stream);
    server.join().expect("server thread");

    // 重连：新实例 + 真实 Server，开会话与空闲后第二请求照常。
    let (name, mut server_file) = production_instance("reconnect");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let mut router = sample_router();
        ipc::serve(&mut server_file, &mut router).map_err(|e| e.to_string())
    });
    let pipe = connect(&name).expect("reconnect overlapped");
    let (mut client, _input) =
        EngineClient::open(DeadlineStream::new(pipe, IO_TIMEOUT), SessionId(3), None)
            .expect("reconnect OpenSession");
    thread::sleep(Duration::from_millis(300));
    client
        .sync_mode(true, FieldGrade::Ordinary, 1)
        .expect("reconnect second request after idle");
    client.close().expect("reconnect close");
    assert_eq!(
        server.join().expect("server thread"),
        Ok(()),
        "reconnect serve loop must end cleanly"
    );
}

/// 对端关闭报 EOF（`Ok(0)`），不是错误，帧边界分辨留给 codec。
#[test]
fn overlapped_read_reports_eof_when_peer_closes() {
    let (name, server_file) = production_instance("peer-close");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        drop(server_file);
    });

    let mut stream = DeadlineStream::new(connect(&name).expect("overlapped connect"), IO_TIMEOUT);
    let mut buf = [0u8; 16];
    assert_eq!(stream.read(&mut buf).expect("peer close is EOF"), 0);
    server.join().expect("server thread");
}
