//! 命名管道客户端的 Windows 回归测试：Server 端按生产参数建实例
//! （生产 SDDL、`PIPE_ACCESS_DUPLEX`、字节模式、`PIPE_WAIT`、64 KiB 缓冲，
//! 与 `qingjian-windows-server` 的 `ipc::pipe::create_instance` 一致），
//! 客户端按生产最小权限 [`CLIENT_ACCESS`] 连。旧 `PIPE_NOWAIT` 路径的诊断
//! 用例把返回码、两端模式与 Server 首读结果打进测试输出，区分
//! 「`SetNamedPipeHandleState` 因权限不足失败」与「模式切到实例级、
//! Server 空闲读被 232 断开」两种签名；修复用例走真实
//! [`EngineClient::open`]（`OpenSession`）+ 空闲后第二请求。
//! B02 多轮压力用例在同一管道名上反复重建，把背压、取消、部分
//! 传输与精确字节叠在同一轮里，预算仍用生产 `IO_TIMEOUT` 不放宽。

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
use qingjian_platform::protocol::{
    ClientMessage, FieldGrade, InputSettings, ServerMessage, SessionId, read_message, write_message,
};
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
    let name = unique_name(tag);
    let file = production_instance_named(&name);
    (name, file)
}

/// 按生产参数在指定名字上建实例：Server 终止后同名重建、客户端同名重连
/// 的恢复用例靠它（生产管道名固定，重启的 Server 占回同一个名字）。
fn production_instance_named(name: &str) -> File {
    let me = UserSid::current().expect("current user sid");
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
            &HSTRING::from(name),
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
    unsafe { File::from_raw_handle(handle.0) }
}

/// 一条 Server 消息的完整帧字节（长度前缀 + JSON），半帧用例拿它切块发。
fn frame_bytes(message: &ServerMessage) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_message(&mut bytes, message).expect("serialize server frame");
    bytes
}

fn session_opened_frame(session: u64) -> Vec<u8> {
    frame_bytes(&ServerMessage::SessionOpened {
        session: SessionId(session),
        input: InputSettings::default(),
    })
}

/// 同名重建前排空正在拆除的旧实例：旧 Server 句柄 drop 后实例拆除是
/// 异步的，同名立刻重建+连接时，客户端可能连上正在拆除的旧实例，
/// hello 写/读到 PipeClosed。连上就断、直到名字无人监听，再建新实例，
/// 消除拆除竞态。多轮同名压力用例每轮之间也靠它。
fn drain_same_name(name: &str) {
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < drain_deadline {
        match connect(name) {
            Ok(pipe) => {
                drop(pipe);
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break,
        }
    }
}

/// 旧连接断掉后，在同一管道名上起真实 Server 并走完开会话 + 第二请求 +
/// 关会话：Server 重启恢复的完整形状（不是换个新名字绕过去）。
fn reconnect_same_name(name: &str, session: u64) {
    drain_same_name(name);
    let mut server_file = production_instance_named(name);
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let mut router = sample_router();
        ipc::serve(&mut server_file, &mut router).map_err(|e| e.to_string())
    });
    let pipe = connect(name).expect("reconnect on same pipe name");
    let (mut client, _input) = EngineClient::open(
        DeadlineStream::new(pipe, IO_TIMEOUT),
        SessionId(session),
        None,
    )
    .expect("reconnect OpenSession on same pipe name");
    client
        .sync_mode(true, FieldGrade::Ordinary, 1)
        .expect("reconnect second request");
    client.close().expect("reconnect close");
    assert_eq!(
        server.join().expect("server thread"),
        Ok(()),
        "reconnect serve loop must end cleanly"
    );
}

/// 确定性伪随机图案：种子与长度都进状态，重复 / 错位 / 截断任何一段
/// 都会让逐字节比对在具体偏移上失败，而不是只对上长度或校验和。
fn stress_payload(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed ^ (len as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (0..len)
        .map(|index| {
            // xorshift64*：无外部依赖、跨轮可复现。
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let mixed = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((mixed >> 56) as u8) ^ (index as u8) ^ ((index >> 8) as u8)
        })
        .collect()
}

/// 精确字节断言：长度先对齐，再报第一个不一致的偏移与两边的值，
/// 避免 `assert_eq!` 把几百 KiB 图案整段打进失败日志。
fn assert_exact_bytes(label: &str, expected: &[u8], actual: &[u8]) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{label}: length mismatch, expected {} bytes, got {}",
        expected.len(),
        actual.len()
    );
    if let Some(offset) = expected
        .iter()
        .zip(actual.iter())
        .position(|(want, got)| want != got)
    {
        panic!(
            "{label}: first mismatch at offset {offset}: expected {:#04x}, got {:#04x}",
            expected[offset], actual[offset]
        );
    }
}

/// 逐段写完整段并统计短写：返回（调用次数，短写次数，单次最大字节）。
/// 单次上限断言锁住重叠写的切段不变量（见 `overlapped` 的
/// `MAX_WRITE_CHUNK`）：段大于管道缓冲时取消可能部分入缓冲却报未写，
/// 重发即重复字节，精确比对之外这里先把形状钉死。
fn write_counting(stream: &mut impl Write, payload: &[u8], label: &str) -> (usize, usize, usize) {
    let mut sent = 0;
    let mut calls = 0;
    let mut partials = 0;
    let mut max_written = 0;
    while sent < payload.len() {
        let written = stream
            .write(&payload[sent..])
            .unwrap_or_else(|error| panic!("{label}: write failed at {sent} bytes: {error:?}"));
        assert!(written > 0, "{label}: write returned 0 at {sent} bytes");
        assert!(
            written <= 8192,
            "{label}: single write of {written} bytes exceeds the 8192 chunk cap"
        );
        calls += 1;
        if written < payload.len() - sent {
            partials += 1;
        }
        max_written = max_written.max(written);
        sent += written;
    }
    (calls, partials, max_written)
}

/// 逐段读满缓冲并统计部分读：返回（调用次数，部分读次数）。
/// EOF 提前到达直接失败并报已读字节数，不把截断当成功。
fn read_counting(stream: &mut impl Read, buf: &mut [u8], label: &str) -> (usize, usize) {
    let mut filled = 0;
    let mut calls = 0;
    let mut partials = 0;
    while filled < buf.len() {
        let read = stream
            .read(&mut buf[filled..])
            .unwrap_or_else(|error| panic!("{label}: read failed at {filled} bytes: {error:?}"));
        assert!(read > 0, "{label}: EOF at {filled} of {} bytes", buf.len());
        calls += 1;
        if read < buf.len() - filled {
            partials += 1;
        }
        filled += read;
    }
    (calls, partials)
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

/// 取消边界：连续取消的重叠读（每次短等后 `CancelIoEx`）不能吃掉或写坏
/// 之后才到的数据，同一缓冲跨轮复用也不能串上一轮的残字节。Server 静默
/// 期间每轮读都应报 would-block（232），放行后两段已知图案逐字节对上。
#[test]
fn cancelled_reads_do_not_lose_or_corrupt_late_data() {
    let (name, server_file) = production_instance("cancel-late");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let first: Vec<u8> = (0..=255u8).collect();
    let second: Vec<u8> = (0..=255u8).rev().collect();
    let server = thread::spawn({
        let first = first.clone();
        let second = second.clone();
        move || {
            wait_client(&server_file);
            release_rx.recv().expect("release signal");
            let mut server_file = server_file;
            server_file.write_all(&first).expect("write first");
            server_file.write_all(&second).expect("write second");
            // 等客户端读完断开，再退出，免得写完立刻关把数据截了。
            let mut byte = [0u8; 1];
            let _ = server_file.read(&mut byte);
        }
    });

    let mut pipe = connect(&name).expect("overlapped connect");
    let mut buf = [0xAAu8; 256];
    for round in 0..20 {
        let error = pipe
            .read(&mut buf)
            .expect_err("silent server read must would-block after cancel");
        assert_eq!(
            error.raw_os_error(),
            Some(232),
            "cancelled read round {round} must report ERROR_NO_DATA, got {error:?}"
        );
        assert!(
            buf.iter().all(|byte| *byte == 0xAA),
            "cancelled read round {round} touched the buffer"
        );
    }
    release_tx.send(()).expect("release server");
    for (label, expected) in [("first", &first), ("second", &second)] {
        buf.fill(0xAA);
        let mut filled = 0;
        let started = Instant::now();
        while filled < buf.len() {
            match pipe.read(&mut buf[filled..]) {
                Ok(0) => panic!("{label} pattern hit EOF at {filled} bytes"),
                Ok(read) => filled += read,
                Err(error) if error.raw_os_error() == Some(232) => {
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "{label} pattern not delivered within 2s"
                    );
                }
                Err(error) => panic!("{label} pattern read failed: {error:?}"),
            }
        }
        assert_eq!(&buf[..], &expected[..], "{label} pattern corrupted");
    }
    drop(pipe);
    server.join().expect("server thread");
}

/// 半帧重组：回包的长度前缀与帧体被切成小块、块间停顿，生产客户端
/// （`EngineClient::open` + `DeadlineStream`）仍应拼出完整帧，且下一帧
/// （关会话）边界对齐、Server 能正常解析。
#[test]
fn half_frame_reply_is_reassembled_then_session_continues() {
    let (name, server_file) = production_instance("half-frame");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let mut server_file = server_file;
        let request: ClientMessage = read_message(&mut server_file)
            .expect("read OpenSession")
            .expect("OpenSession present");
        assert!(
            matches!(request, ClientMessage::OpenSession { session, .. } if session == SessionId(11)),
            "unexpected first request: {request:?}"
        );
        let frame = session_opened_frame(11);
        // 长度前缀切 1+2+1，帧体切两半，块间停顿逼客户端多轮取消重试。
        let body_mid = 4 + (frame.len() - 4) / 2;
        for chunk in [
            &frame[..1],
            &frame[1..3],
            &frame[3..4],
            &frame[4..body_mid],
            &frame[body_mid..],
        ] {
            server_file.write_all(chunk).expect("write frame chunk");
            thread::sleep(Duration::from_millis(30));
        }
        let next: ClientMessage = read_message(&mut server_file)
            .expect("read CloseSession")
            .expect("CloseSession present");
        assert!(
            matches!(next, ClientMessage::CloseSession { session } if session == SessionId(11)),
            "frame boundary lost after half-frame reply: {next:?}"
        );
    });

    let pipe = connect(&name).expect("overlapped connect");
    let (client, _input) =
        EngineClient::open(DeadlineStream::new(pipe, IO_TIMEOUT), SessionId(11), None)
            .expect("OpenSession over half-frame reply");
    client.close().expect("close after half-frame reply");
    server.join().expect("server thread");
}

/// 短写：载荷远大于 64 KiB 管道缓冲、Server 慢读时，生产流的单次写会
/// 短写返回；逐段续写后 Server 收到的字节必须与发出的一字不差。
#[test]
fn short_writes_deliver_large_payload_intact() {
    // 256 KiB = 4 倍管道缓冲，足够逼出短写；再大则慢排空（每读一拍）在
    // CI 负载下会耗尽全体写共用的 2 秒窗口，误报超时毒化。
    let payload: Vec<u8> = (0..256 * 1024usize).map(|i| (i % 251) as u8).collect();
    let (name, server_file) = production_instance("short-write");
    let server = thread::spawn({
        let expected_len = payload.len();
        move || {
            wait_client(&server_file);
            let mut server_file = server_file;
            let mut received = Vec::with_capacity(expected_len);
            let mut chunk = [0u8; 8192];
            while received.len() < expected_len {
                let read = server_file.read(&mut chunk).expect("server read");
                assert!(read > 0, "server hit EOF at {} bytes", received.len());
                received.extend_from_slice(&chunk[..read]);
                thread::sleep(Duration::from_millis(1));
            }
            received
        }
    });

    let mut stream = DeadlineStream::new(connect(&name).expect("overlapped connect"), IO_TIMEOUT);
    let started = Instant::now();
    let mut sent = 0;
    let mut calls = 0;
    let mut partials = 0;
    while sent < payload.len() {
        let written = stream
            .write(&payload[sent..])
            .expect("short-write continuation");
        assert!(written > 0, "write returned 0 at {sent} bytes");
        calls += 1;
        if written < payload.len() - sent {
            partials += 1;
        }
        sent += written;
    }
    eprintln!(
        "short-write diagnostic: calls={calls} partials={partials} elapsed={:?}",
        started.elapsed()
    );
    assert!(
        partials >= 1,
        "256 KiB over a 64 KiB buffer must short-write"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "short writes exceeded the call deadline: {:?}",
        started.elapsed()
    );
    drop(stream);
    assert_eq!(
        server.join().expect("server thread"),
        payload,
        "server received corrupted payload"
    );
}

/// Server 半帧终止：回包发一半就断，客户端开会话应立刻报半帧错误
/// （不是干净关闭、不是挂满截止），随后同名新 Server 能正常重连。
#[test]
fn server_terminating_mid_frame_errors_then_same_name_recovers() {
    let (name, server_file) = production_instance("mid-frame-kill");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let mut server_file = server_file;
        let _request: ClientMessage = read_message(&mut server_file)
            .expect("read OpenSession")
            .expect("OpenSession present");
        let frame = session_opened_frame(12);
        server_file
            .write_all(&frame[..frame.len() / 2])
            .expect("write half frame");
        // 句柄随线程结束 drop：Server 进程终止的等价形状。
    });

    let pipe = connect(&name).expect("overlapped connect");
    let started = Instant::now();
    let error = match EngineClient::open(DeadlineStream::new(pipe, IO_TIMEOUT), SessionId(12), None)
    {
        Ok(_) => panic!("half-frame termination must fail the open"),
        Err(error) => error,
    };
    eprintln!("mid-frame kill diagnostic: error={error:?}");
    assert!(
        format!("{error:?}").contains("UnexpectedEof"),
        "half-frame termination must surface UnexpectedEof, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "half-frame termination hung the client: {:?}",
        started.elapsed()
    );
    server.join().expect("server thread");
    reconnect_same_name(&name, 13);
}

/// Server 在请求途中终止：已开会话的下一次调用应立刻报关闭（不等满
/// 截止），随后同名新 Server 能正常重连开会话。
#[test]
fn server_terminating_mid_call_errors_then_same_name_recovers() {
    let (name, server_file) = production_instance("mid-call-kill");
    let server = thread::spawn(move || {
        wait_client(&server_file);
        let mut server_file = server_file;
        let _request: ClientMessage = read_message(&mut server_file)
            .expect("read OpenSession")
            .expect("OpenSession present");
        server_file
            .write_all(&session_opened_frame(14))
            .expect("write SessionOpened");
        let _request: ClientMessage = read_message(&mut server_file)
            .expect("read SyncMode")
            .expect("SyncMode present");
        // 不回话直接断：Server 在处理途中终止。
    });

    let pipe = connect(&name).expect("overlapped connect");
    let (mut client, _input) =
        EngineClient::open(DeadlineStream::new(pipe, IO_TIMEOUT), SessionId(14), None)
            .expect("OpenSession before kill");
    let started = Instant::now();
    let error = client
        .sync_mode(true, FieldGrade::Ordinary, 1)
        .expect_err("mid-call termination must fail the call");
    eprintln!("mid-call kill diagnostic: error={error:?}");
    assert!(
        format!("{error:?}").contains("Closed"),
        "frame-boundary termination must surface Closed, got {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "mid-call termination hung the client: {:?}",
        started.elapsed()
    );
    drop(client);
    server.join().expect("server thread");
    reconnect_same_name(&name, 15);
}

/// 超时毒化边界（真实管道）：静默 Server 让读超时后，同一条流的后续
/// 读 / 写立刻 BrokenPipe、不再碰管道；断开后同名新 Server 正常重连。
#[test]
fn timed_out_stream_is_poisoned_then_same_name_recovers() {
    let (name, server_file) = production_instance("poison-reconnect");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        wait_client(&server_file);
        release_rx.recv().expect("release signal");
        // drop 句柄：静默 Server 终止。
    });

    let mut stream = DeadlineStream::new(
        connect(&name).expect("overlapped connect"),
        Duration::from_millis(150),
    );
    let error = stream
        .read(&mut [0u8; 16])
        .expect_err("silent server must time out");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let started = Instant::now();
    assert_eq!(
        stream.write_all(b"x").expect_err("poisoned write").kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        stream
            .read(&mut [0u8; 16])
            .expect_err("poisoned read")
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "poisoned stream must fail immediately, took {:?}",
        started.elapsed()
    );
    drop(stream);
    release_tx.send(()).expect("release server");
    server.join().expect("server thread");
    reconnect_same_name(&name, 16);
}

/// 多轮组合压力（B02）：同一管道名连续 6 轮重建，每轮把背压、取消、
/// 部分传输、精确字节叠在一起走，而不是只放大负载或放宽预算——
/// 写 + 回读仍共用生产 `IO_TIMEOUT`（2 秒）一个窗口，逐轮断言不超。
/// 每轮形状都不同：载荷 / 回包长度跨 64 KiB 缓冲的整数倍 ±1 与
/// 切段边界、图案种子、Server 慢读尺寸表、回包切块与停顿节奏、
/// 是否先让缓冲填满再排空，全部随轮次轮换。任一轮取消吃字节、
/// 短写重复、部分读错位或同名重建串到旧实例，精确比对都会在
/// 具体轮次 / 偏移上失败。最后一轮后同名起真实 Server 开会话，
/// 证明压力轮次之后生产路径仍通。
#[test]
fn backpressure_cancel_partial_exact_bytes_same_name_rounds() {
    let name = unique_name("stress-rounds");
    // （上行载荷，回包）长度表：都大于 64 KiB 缓冲逼出背压，
    // 且逐轮落在缓冲 / 切段边界的不同侧。
    let rounds = [
        (128 * 1024 + 1, 96 * 1024 + 13),
        (192 * 1024 - 1, 64 * 1024 + 1),
        (160 * 1024 + 8191, 128 * 1024 - 1),
        (128 * 1024 - 8191, 80 * 1024 + 4093),
        (224 * 1024 + 1, 96 * 1024 - 13),
        (192 * 1024 + 13, 112 * 1024 + 1),
    ];
    for (round, (payload_len, reply_len)) in rounds.into_iter().enumerate() {
        if round > 0 {
            drain_same_name(&name);
        }
        let payload = stress_payload(0xB02_0001 ^ round as u64, payload_len);
        let reply = stress_payload(0xB02_8001 ^ round as u64, reply_len);
        let server_file = production_instance_named(&name);
        let server = thread::spawn({
            let reply = reply.clone();
            move || {
                wait_client(&server_file);
                // 奇数轮先不读，让上行缓冲真正填满再排空（背压峰值）；
                // 偶数轮立刻慢读，背压与排空交叠。
                if round % 2 == 1 {
                    thread::sleep(Duration::from_millis(60));
                }
                let mut server_file = server_file;
                // 慢读：尺寸表含 1 字节读，轮换起点随轮次移，
                // 部分传输的切分点每轮都不同。
                let read_sizes = [4093usize, 1, 8191, 997];
                let mut received = Vec::with_capacity(payload_len);
                let mut reads = 0usize;
                while received.len() < payload_len {
                    let want = read_sizes[(round + reads) % read_sizes.len()]
                        .min(payload_len - received.len());
                    let mut chunk = vec![0u8; want];
                    let read = server_file.read(&mut chunk).expect("server slow read");
                    assert!(
                        read > 0,
                        "round {round}: server EOF at {} of {payload_len} bytes",
                        received.len()
                    );
                    received.extend_from_slice(&chunk[..read]);
                    reads += 1;
                    if reads.is_multiple_of(4) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                // 回包切小块发，块间停顿超过单次重叠读的短等（10ms），
                // 逼客户端读侧反复取消重试；停顿节奏随轮次轮换。
                let reply_sizes = [1usize, 3, 4093, 8191, 997];
                let mut sent = 0usize;
                let mut writes = 0usize;
                while sent < reply.len() {
                    let want =
                        reply_sizes[(round + writes) % reply_sizes.len()].min(reply.len() - sent);
                    server_file
                        .write_all(&reply[sent..sent + want])
                        .expect("server reply chunk");
                    sent += want;
                    writes += 1;
                    if writes.is_multiple_of(8) {
                        thread::sleep(Duration::from_millis(30));
                    } else if writes.is_multiple_of(4) {
                        thread::sleep(Duration::from_millis(12));
                    }
                }
                // 等客户端确认收满再关：写完立刻 drop 可能截掉
                // 还在管道缓冲里的回包尾部（与取消用例同理）。
                let mut ack = [0u8; 1];
                server_file.read_exact(&mut ack).expect("read client ack");
                assert_eq!(ack, [0x5A], "round {round}: ack byte corrupted");
                received
            }
        });

        let mut pipe = connect(&name).expect("stress connect on same pipe name");
        // 先裸跑取消读：Server 还没回话，每次重叠读短等后取消，
        // 必须报 would-block 且不碰缓冲，之后的数据不能被吃掉。
        let mut probe = [0xAAu8; 256];
        for cancel in 0..8 {
            let error = pipe
                .read(&mut probe)
                .expect_err("silent round must would-block after cancel");
            assert_eq!(
                error.raw_os_error(),
                Some(232),
                "round {round} cancel {cancel} must report ERROR_NO_DATA, got {error:?}"
            );
            assert!(
                probe.iter().all(|byte| *byte == 0xAA),
                "round {round} cancel {cancel} touched the buffer"
            );
        }

        // 生产形状：写 + 回读共用 IO_TIMEOUT 一个窗口，不放宽。
        let mut stream = DeadlineStream::new(pipe, IO_TIMEOUT);
        let started = Instant::now();
        let (write_calls, write_partials, max_written) =
            write_counting(&mut stream, &payload, "stress upload");
        let mut received_reply = vec![0xAAu8; reply_len];
        let (read_calls, read_partials) =
            read_counting(&mut stream, &mut received_reply, "stress reply");
        let elapsed = started.elapsed();
        eprintln!(
            "stress round {round}: payload={payload_len} reply={reply_len} \
             write_calls={write_calls} write_partials={write_partials} \
             max_written={max_written} read_calls={read_calls} \
             read_partials={read_partials} elapsed={elapsed:?}"
        );
        assert!(
            write_partials >= 1 && read_partials >= 1,
            "round {round}: both directions must partial-transfer \
             (write_partials={write_partials}, read_partials={read_partials})"
        );
        assert!(
            elapsed < IO_TIMEOUT,
            "round {round}: upload+reply exceeded the shared {IO_TIMEOUT:?} \
             budget, took {elapsed:?}"
        );
        assert_exact_bytes(&format!("round {round} reply"), &reply, &received_reply);

        // 确认收满后 Server 关闭，客户端读到干净 EOF（下一轮同名重建）。
        stream.write_all(&[0x5A]).expect("send ack");
        let mut tail = [0u8; 1];
        assert_eq!(
            stream.read(&mut tail).expect("round end is EOF"),
            0,
            "round {round}: expected EOF after server close"
        );
        drop(stream);
        let received = server.join().expect("server thread");
        assert_exact_bytes(&format!("round {round} upload"), &payload, &received);
    }

    // 压力轮次之后，同一名字上真实 Server 开会话 + 第二请求照常。
    reconnect_same_name(&name, 30);
}

/// 写侧取消不重复字节（B02）：Server 不读、缓冲填满后，裸重叠写
/// 反复短等超时被取消，每次都必须报 would-block 且一字节不入缓冲；
/// 放行排空后从同一偏移续写，Server 收到的序列逐字节精确——
/// 取消若部分入缓冲，续写就会重复一段、偏移整体错位，这里当场暴露。
/// 读满载荷后 Server 继续读到 EOF 独立核对尾部：取消 / 续写若多塞
/// 任何额外尾字节，这里当场暴露，不靠「读满预期长度」掩盖。
/// 每次取消的实际时延逐个量：短等 10 ms + 取消收尾必须远小于
/// 生产 2 秒预算（极端取消不冻结宿主），最大值打进测试输出。
/// 同名连跑 3 轮，长度与种子逐轮不同；续写阶段仍卡 2 秒预算，
/// 不靠放宽截止把慢排空熬过去。
#[test]
fn cancelled_writes_under_backpressure_do_not_duplicate_bytes_rounds() {
    let name = unique_name("cancel-write-rounds");
    let rounds = [512 * 1024usize, 448 * 1024 + 1, 384 * 1024 - 1];
    for (round, payload_len) in rounds.into_iter().enumerate() {
        if round > 0 {
            drain_same_name(&name);
        }
        let payload = stress_payload(0xB02_4001 ^ round as u64, payload_len);
        let server_file = production_instance_named(&name);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            wait_client(&server_file);
            // 不读：等客户端把缓冲填满并完成取消轮次后再排空。
            release_rx.recv().expect("release signal");
            let mut server_file = server_file;
            let read_sizes = [8191usize, 4093, 1, 997];
            let mut received = Vec::with_capacity(payload_len);
            let mut reads = 0usize;
            while received.len() < payload_len {
                let want = read_sizes[(round + reads) % read_sizes.len()]
                    .min(payload_len - received.len());
                let mut chunk = vec![0u8; want];
                let read = server_file.read(&mut chunk).expect("server drain read");
                assert!(
                    read > 0,
                    "round {round}: server EOF at {} of {payload_len} bytes",
                    received.len()
                );
                received.extend_from_slice(&chunk[..read]);
                reads += 1;
                if reads.is_multiple_of(4) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            // 独立尾部核对：客户端已 drop，继续读到 EOF。
            // 载荷之外多出任何一字节（取消部分入缓冲后又续写
            // 重复的尾巴）都会在这里现形。
            let mut extra = Vec::new();
            let mut tail = [0u8; 8192];
            loop {
                match server_file.read(&mut tail) {
                    Ok(0) => break,
                    Ok(read) => extra.extend_from_slice(&tail[..read]),
                    Err(error)
                        if error.kind() == io::ErrorKind::BrokenPipe
                            || error.raw_os_error() == Some(109) =>
                    {
                        break;
                    }
                    Err(error) => panic!("round {round}: tail read failed: {error:?}"),
                }
            }
            (received, extra)
        });

        let mut pipe = connect(&name).expect("cancel-write connect on same pipe name");
        // 填满缓冲后连取消 32 次：每次重试的都是同一偏移的同一段，
        // 取消必须整段未写（sent 不动），否则续写必然重复。
        // 逐个量取消时延：极端连取消也不能把宿主冻到接近 2 秒预算。
        let mut sent = 0usize;
        let mut cancelled = 0usize;
        let mut max_cancel_latency = Duration::ZERO;
        let cancel_phase_started = Instant::now();
        while cancelled < 32 {
            let write_started = Instant::now();
            match pipe.write(&payload[sent..]) {
                Ok(written) => {
                    assert!(
                        written > 0 && written <= 8192,
                        "round {round}: write of {written} bytes at {sent} \
                         breaks the chunk cap"
                    );
                    sent += written;
                    assert!(
                        sent < payload_len,
                        "round {round}: payload fit without backpressure \
                         (sent {sent} of {payload_len}); buffer never filled"
                    );
                }
                Err(error) if error.raw_os_error() == Some(232) => {
                    cancelled += 1;
                    max_cancel_latency = max_cancel_latency.max(write_started.elapsed());
                }
                Err(error) => {
                    panic!("round {round}: write failed at {sent} bytes: {error:?}")
                }
            }
        }
        // 已接受量只作下限 sanity（管道配额的实际可用量可能小于
        // 名义 64 KiB）；背压成立的证据是同一偏移连取消 32 次。
        assert!(
            sent >= BUFFER_SIZE as usize / 2,
            "round {round}: only {sent} bytes accepted before would-block, \
             pipe buffer was not filled"
        );
        // 极端取消时限：单次取消收尾远小于生产预算，连取消 32 次
        // 的整段也不许接近冻结宿主的量级。阈值留足 CI 调度余量，
        // 仍能抓住「取消等完成不受约束地挂住」这类回归。
        assert!(
            max_cancel_latency < Duration::from_millis(500),
            "round {round}: slowest cancelled write took {max_cancel_latency:?}, \
             must stay far below the {IO_TIMEOUT:?} budget"
        );
        assert!(
            cancel_phase_started.elapsed() < IO_TIMEOUT,
            "round {round}: 32 cancelled writes took {:?}, \
             must stay below the {IO_TIMEOUT:?} budget",
            cancel_phase_started.elapsed()
        );

        // 放行排空，从取消的同一偏移续写；would-block 就等一拍重试，
        // 总时长卡生产预算，不放宽。
        release_tx.send(()).expect("release server drain");
        let started = Instant::now();
        while sent < payload_len {
            match pipe.write(&payload[sent..]) {
                Ok(written) => {
                    assert!(
                        written > 0 && written <= 8192,
                        "round {round}: resume write of {written} bytes \
                         at {sent} breaks the chunk cap"
                    );
                    sent += written;
                }
                Err(error) if error.raw_os_error() == Some(232) => {
                    cancelled += 1;
                    assert!(
                        started.elapsed() < IO_TIMEOUT,
                        "round {round}: resume exceeded the {IO_TIMEOUT:?} \
                         budget at {sent} of {payload_len} bytes"
                    );
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    panic!("round {round}: resume write failed at {sent} bytes: {error:?}")
                }
            }
        }
        assert!(
            started.elapsed() < IO_TIMEOUT,
            "round {round}: resume exceeded the {IO_TIMEOUT:?} budget, \
             took {:?}",
            started.elapsed()
        );
        eprintln!(
            "cancel-write round {round}: payload={payload_len} \
             cancelled_writes={cancelled} max_cancel_latency={max_cancel_latency:?} \
             resume_elapsed={:?}",
            started.elapsed()
        );
        drop(pipe);
        let (received, extra) = server.join().expect("server thread");
        assert_exact_bytes(
            &format!("round {round} cancelled-write upload"),
            &payload,
            &received,
        );
        assert!(
            extra.is_empty(),
            "round {round}: receiver got {} extra tail bytes after the \
             payload (first bytes: {:02x?}); cancelled writes must not \
             leave tail bytes behind",
            extra.len(),
            &extra[..extra.len().min(16)]
        );
    }
}

/// 半帧重组多轮（B02）：同一管道名连跑 4 轮生产开会话，回包帧的
/// 切分点逐轮轮换（长度前缀 1/2/3 字节处、帧体不同比例处、末字节
/// 单独发），块间停顿超过单次重叠读短等、逼取消重试；每轮仍卡
/// 生产 `IO_TIMEOUT`，且关会话帧边界对齐、Server 解析无误。
/// 单轮半帧已有用例，这里补的是同名反复重建下切分形状变化时
/// 帧边界不串轮、不丢字节。
#[test]
fn half_frame_reply_rounds_on_same_name() {
    let name = unique_name("half-frame-rounds");
    for round in 0..4u64 {
        if round > 0 {
            drain_same_name(&name);
        }
        let session = 40 + round;
        let server_file = production_instance_named(&name);
        let server = thread::spawn(move || {
            wait_client(&server_file);
            let mut server_file = server_file;
            let request: ClientMessage = read_message(&mut server_file)
                .expect("read OpenSession")
                .expect("OpenSession present");
            assert!(
                matches!(request, ClientMessage::OpenSession { session: got, .. } if got == SessionId(session)),
                "round {round}: unexpected first request: {request:?}"
            );
            let frame = session_opened_frame(session);
            // 切分点随轮次轮换：前缀内、帧头边界、帧体 1/2..1/5 处、
            // 末字节前。排序去重后逐块发，块间停顿逼取消重试。
            let mut splits = vec![
                1,
                2 + round as usize,
                4,
                4 + (frame.len() - 4) / (round as usize + 2),
                frame.len() - 1,
            ];
            splits.sort_unstable();
            splits.dedup();
            let mut start = 0usize;
            for end in splits {
                if end <= start || end >= frame.len() {
                    continue;
                }
                server_file
                    .write_all(&frame[start..end])
                    .expect("write frame chunk");
                start = end;
                thread::sleep(Duration::from_millis(25));
            }
            server_file
                .write_all(&frame[start..])
                .expect("write frame tail");
            let next: ClientMessage = read_message(&mut server_file)
                .expect("read CloseSession")
                .expect("CloseSession present");
            assert!(
                matches!(next, ClientMessage::CloseSession { session: got } if got == SessionId(session)),
                "round {round}: frame boundary lost after half-frame reply: {next:?}"
            );
        });

        let pipe = connect(&name).expect("half-frame connect on same pipe name");
        let started = Instant::now();
        let (client, _input) = EngineClient::open(
            DeadlineStream::new(pipe, IO_TIMEOUT),
            SessionId(session),
            None,
        )
        .unwrap_or_else(|error| {
            panic!("round {round}: OpenSession over half-frame reply: {error:?}")
        });
        assert!(
            started.elapsed() < IO_TIMEOUT,
            "round {round}: half-frame open exceeded the {IO_TIMEOUT:?} budget, \
             took {:?}",
            started.elapsed()
        );
        client.close().expect("close after half-frame reply");
        server.join().expect("server thread");
    }
}

/// 取消尾部多字节（B02）：静默期连续取消读，缓冲尾部哨兵一字节
/// 都不能被碰；放行后载荷尾部是被切开的多字节 UTF-8（切点落在
/// 字符中间）+ 尾哨兵，逐字节精确到达，载荷之外的缓冲尾部
/// 仍是哨兵——取消不能吃尾、不能串尾、不能越界写尾。
#[test]
fn cancelled_reads_preserve_multibyte_tail_exactly() {
    let (name, server_file) = production_instance("cancel-tail");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let mut payload = stress_payload(0x7A11, 257);
    // 尾部多字节：3 字节汉字 + 3 字节符号，发送时在字符中间切开。
    payload.extend_from_slice("尾✓".as_bytes());
    payload.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let server = thread::spawn({
        let payload = payload.clone();
        move || {
            wait_client(&server_file);
            release_rx.recv().expect("release signal");
            let mut server_file = server_file;
            // 切点落在「尾」的第一个字节后、以及尾哨兵中间。
            let split = payload.len() - 9;
            server_file
                .write_all(&payload[..split])
                .expect("write payload head");
            thread::sleep(Duration::from_millis(30));
            server_file
                .write_all(&payload[split..payload.len() - 2])
                .expect("write payload tail part");
            thread::sleep(Duration::from_millis(30));
            server_file
                .write_all(&payload[payload.len() - 2..])
                .expect("write payload last bytes");
            let mut byte = [0u8; 1];
            let _ = server_file.read(&mut byte);
        }
    });

    let mut pipe = connect(&name).expect("overlapped connect");
    // 缓冲比载荷长：尾部哨兵区取消期与读满后都必须原样。
    let mut buf = vec![0xA5u8; payload.len() + 64];
    for round in 0..12 {
        let error = pipe
            .read(&mut buf)
            .expect_err("silent server read must would-block after cancel");
        assert_eq!(
            error.raw_os_error(),
            Some(232),
            "cancel round {round} must report ERROR_NO_DATA, got {error:?}"
        );
        assert!(
            buf.iter().all(|byte| *byte == 0xA5),
            "cancel round {round} touched buffer head or tail sentinel"
        );
    }
    release_tx.send(()).expect("release server");
    let started = Instant::now();
    let mut filled = 0;
    while filled < payload.len() {
        match pipe.read(&mut buf[filled..payload.len()]) {
            Ok(0) => panic!("tail payload hit EOF at {filled} bytes"),
            Ok(read) => filled += read,
            Err(error) if error.raw_os_error() == Some(232) => {
                assert!(
                    started.elapsed() < IO_TIMEOUT,
                    "tail payload not delivered within production IO_TIMEOUT"
                );
            }
            Err(error) => panic!("tail payload read failed: {error:?}"),
        }
    }
    assert_exact_bytes(
        "cancelled-read multibyte tail",
        &payload,
        &buf[..payload.len()],
    );
    assert_eq!(
        &buf[payload.len() - 10..payload.len()],
        "尾✓"
            .as_bytes()
            .iter()
            .chain([0xDE, 0xAD, 0xBE, 0xEF].iter())
            .copied()
            .collect::<Vec<_>>()
            .as_slice(),
        "multibyte tail bytes corrupted"
    );
    assert!(
        buf[payload.len()..].iter().all(|byte| *byte == 0xA5),
        "read wrote past payload into tail sentinel"
    );
    drop(pipe);
    server.join().expect("server thread");
}

/// 真实时限 + 同名恢复（B02 能做的安装宿主恢复形状）：静默 Server
/// 下生产 `IO_TIMEOUT`（2 秒）读必须在时限附近超时——不提前误报、
/// 不远超冻结宿主；超时毒化后同名起真实 Server（生产参数实例 +
/// 真实 Router）开会话、第二请求、关会话完整恢复。已安装 exe /
/// TSF DLL 宿主本身不在本用例内，需安装包烟测 + 真机验收。
#[test]
fn production_timeout_is_real_then_same_name_recovers() {
    let (name, server_file) = production_instance("real-deadline");
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        wait_client(&server_file);
        release_rx.recv().expect("release signal");
    });
    let mut stream = DeadlineStream::new(connect(&name).expect("overlapped connect"), IO_TIMEOUT);
    let started = Instant::now();
    let error = stream
        .read(&mut [0u8; 16])
        .expect_err("silent server must time out at production deadline");
    let elapsed = started.elapsed();
    eprintln!("production deadline diagnostic: elapsed={elapsed:?} error={error:?}");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        elapsed + Duration::from_millis(100) >= IO_TIMEOUT,
        "read timed out early at {elapsed:?}, production limit is {IO_TIMEOUT:?}"
    );
    assert!(
        elapsed < IO_TIMEOUT + Duration::from_millis(500),
        "read exceeded production limit by too much: {elapsed:?} vs {IO_TIMEOUT:?}"
    );
    // 毒化：后续读写立刻失败，不再碰管道冻结宿主。
    assert_eq!(
        stream.write_all(b"x").expect_err("poisoned write").kind(),
        io::ErrorKind::BrokenPipe
    );
    drop(stream);
    release_tx.send(()).expect("release server");
    server.join().expect("server thread");
    reconnect_same_name(&name, 21);
}
