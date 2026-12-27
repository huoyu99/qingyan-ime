//! `cfg(windows)`：打开 Server 的命名管道，得到一条双工流交给 [`EngineClient`](super::EngineClient)。
//!
//! 管道名按用户与登录会话算（[`qingjian_platform::pipe`]）；连上先认对面是不是我们的 Server，
//! 认不出来按连不上处理（#699）：抢先占了管道名的别的进程拿不到按键与光标前文。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE};
use windows::Win32::System::Pipes::{
    NAMED_PIPE_MODE, PIPE_NOWAIT, PIPE_READMODE_BYTE, PeekNamedPipe, SetNamedPipeHandleState,
    WaitNamedPipeW,
};
use windows::core::HSTRING;

use qingjian_platform::pipe::{CLIENT_ACCESS, CLIENT_QOS, UserSid, pipe_name, server_is_trusted};

use super::DeadlineStream;
use crate::com::service::launch::server_exe;

/// 一次调用（写请求 + 读回包）的总超时：Server 卡住时宿主应用 UI 线程
/// 最多等这么久，超时按连接错误处理（断开重连），不无限冻住所有挂输入法的应用。
/// 读、写共享同一个截止，见 [`DeadlineStream`]。
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// 连好的命名管道（非阻塞模式 + 共享总截止）。对端关闭时读到 EOF；
/// `flush` 落到 `File` 上是空操作（管道上 `FlushFileBuffers` 会阻塞到对端读完）。
pub type PipeStream = DeadlineStream<PipeFile>;

/// 非阻塞管道文件：`PIPE_NOWAIT` 下空读实测返回 `Ok(0)`（不是文档写的
/// `ERROR_NO_DATA` 错误），与对端关闭的 EOF 长得一模一样。直接把 `File`
/// 交给 [`DeadlineStream`]，等回包的第一读就会误判 EOF 断开——真管道
/// 单测 echo/silent/reconnect 三例全挂在此（CI 实测，2026-12-27）。
/// 这里在 `Ok(0)` 时用 `PeekNamedPipe` 分辨：连接还在（哪怕暂无数据）
/// 报 `ERROR_NO_DATA` 让上层轮询到截止；peek 失败才是真断开，交回 EOF。
pub struct PipeFile(File);

impl Read for PipeFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Ok(0) if !buf.is_empty() => {
                let mut available = 0u32;
                let peeked = unsafe {
                    PeekNamedPipe(
                        HANDLE(self.0.as_raw_handle()),
                        None,
                        0,
                        None,
                        Some(&raw mut available),
                        None,
                    )
                };
                match peeked {
                    // 连接还在：没数据（或数据刚到）都按 would-block，
                    // DeadlineStream 等一拍重读，截止内必拿到或超时。
                    Ok(()) => Err(io::Error::from_raw_os_error(232)),
                    // peek 失败（ERROR_BROKEN_PIPE 等）：对端真关了。
                    Err(_) => Ok(0),
                }
            }
            result => result,
        }
    }
}

impl Write for PipeFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// 实例都被占着时等一个可用实例的超时（毫秒）与重试次数。要短：这里在应用 UI 线程上，等久了 TSF 看门狗会切走输入法。
const BUSY_WAIT_MS: u32 = 300;
const BUSY_RETRIES: u32 = 1;

/// 连本用户、本登录会话的 Server，并确认对面就是 DLL 同目录的 `qingjian-server.exe`。
pub fn connect_default() -> io::Result<PipeStream> {
    let me = UserSid::current()?;
    let expected = server_exe()
        .ok_or_else(|| io::Error::other("cannot locate qingjian-server.exe next to the DLL"))?;
    let file = connect(&pipe_name(&me)?)?;
    if !server_is_trusted(HANDLE(file.as_raw_handle()), &expected, &me) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the pipe server is not our qingjian-server",
        ));
    }
    into_nonblocking(file, IO_TIMEOUT)
}

/// 切非阻塞并套共享总截止：Server 卡住不冻宿主 UI 线程。
/// 单独拆出来给真管道单测用假 server 走同一条路径
/// （含 `CLIENT_ACCESS` 权限与 `SetNamedPipeHandleState` 兼容性）。
fn into_nonblocking(file: File, timeout: Duration) -> io::Result<PipeStream> {
    let mode: NAMED_PIPE_MODE = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    unsafe { SetNamedPipeHandleState(HANDLE(file.as_raw_handle()), Some(&mode), None, None) }
        .map_err(io::Error::other)?;
    Ok(DeadlineStream::new(PipeFile(file), timeout))
}

/// 打开管道。只要读 + 写数据 + 写属性的权限（写属性供 `SetNamedPipeHandleState`
/// 切非阻塞），模拟级别只给识别级（见 [`CLIENT_ACCESS`]、[`CLIENT_QOS`]）。
pub fn connect(name: &str) -> io::Result<File> {
    let mut attempts = 0;
    loop {
        match OpenOptions::new()
            .access_mode(CLIENT_ACCESS)
            .security_qos_flags(CLIENT_QOS)
            .share_mode(0)
            .open(name)
        {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                    && attempts < BUSY_RETRIES =>
            {
                attempts += 1;
                let _ = unsafe { WaitNamedPipeW(&HSTRING::from(name), BUSY_WAIT_MS) };
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::windows::io::FromRawHandle;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    use windows::Win32::Foundation::ERROR_PIPE_CONNECTED;
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use super::*;

    fn unique_name(tag: &str) -> String {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\qingyan-acceptance-{tag}-{}-{seq}",
            std::process::id()
        )
    }

    /// 假 Named Pipe server（单实例、字节模式、阻塞端）。
    fn fake_server(name: &str) -> File {
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        assert!(!handle.is_invalid(), "建假管道失败：{name}");
        unsafe { File::from_raw_handle(handle.0) }
    }

    /// 假 server + 按产品路径连上的客户端（`CLIENT_ACCESS` 权限、
    /// 切 `PIPE_NOWAIT`、套共享总截止）。权限不兼容时
    /// `into_nonblocking` 在这里就红，不用等真机连不上才发现。
    fn fake_pair(name: &str, timeout: Duration) -> (File, PipeStream) {
        let server = fake_server(name);
        let raw_client = connect(name).expect("按 DLL 权限连假管道");
        // 顺序不能反：先 ConnectNamedPipe 再切 PIPE_NOWAIT。
        // PIPE_NOWAIT 是管道实例级模式、两端共享；客户端在服务端
        // Connect 之前就切非阻塞时，实例还没真正连上，客户端读
        // 直接拿到 EOF（UnexpectedEof）而不是没数据的
        // ERROR_NO_DATA，DeadlineStream 无从重试到超时，echo /
        // silent / reconnect 三个用例全挂在 EOF 上（CI 实测）。
        // 客户端先打开时 Connect 报 ERROR_PIPE_CONNECTED，那是已连上。
        match unsafe { ConnectNamedPipe(HANDLE(server.as_raw_handle()), None) } {
            Ok(()) => {}
            Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            Err(error) => panic!("假 server ConnectNamedPipe 失败：{error}"),
        }
        let client = into_nonblocking(raw_client, timeout).expect("切非阻塞（权限兼容）");
        (server, client)
    }

    /// 假 server 端读写：PIPE_NOWAIT 实例级共享，客户端切非阻塞后
    /// server 端也非阻塞，没数据 / 缓冲满报 ERROR_NO_DATA(232) /
    /// WouldBlock。直接 read_exact/write_all 会在数据到之前就报错、
    /// 线程 panic 关掉 server，客户端随即 EOF——正是 echo 用例的
    /// 挂法。这里按阻塞语义重试到成功或真错误，带总时限防挂死。
    fn server_retry<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match op() {
                Err(error)
                    if (error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::Interrupted
                        || error.raw_os_error() == Some(232))
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                result => return result,
            }
        }
    }

    fn server_read_exact(server: &mut File, buf: &mut [u8]) {
        let mut filled = 0;
        while filled < buf.len() {
            let read = server_retry(|| server.read(&mut buf[filled..])).unwrap();
            if read == 0 {
                // NOWAIT 空读返回 0 不等于 EOF，等数据到。
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            filled += read;
        }
    }

    fn server_write_all(server: &mut File, data: &[u8]) {
        let mut written = 0;
        while written < data.len() {
            written += server_retry(|| server.write(&data[written..])).unwrap();
        }
    }

    #[test]
    fn echo_roundtrip_over_real_pipe() {
        let (mut server, mut client) = fake_pair(&unique_name("echo"), IO_TIMEOUT);
        let echo = std::thread::spawn(move || {
            let mut buf = [0u8; 5];
            server_read_exact(&mut server, &mut buf);
            server_write_all(&mut server, &buf);
        });
        client.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        echo.join().unwrap();
    }

    #[test]
    fn silent_server_read_times_out_and_poisons() {
        let (_server, mut client) =
            fake_pair(&unique_name("silent-read"), Duration::from_millis(300));
        let start = Instant::now();
        let error = client.read_exact(&mut [0u8; 4]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(start.elapsed() < Duration::from_secs(5));
        // 超时后流已毒化：后续读写立刻 BrokenPipe，逼断开重连，
        // 不拿半帧对不齐的流继续读下一帧。
        let start = Instant::now();
        assert_eq!(
            client.write_all(b"x").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn unread_server_write_times_out_and_poisons() {
        let (_server, mut client) =
            fake_pair(&unique_name("silent-write"), Duration::from_millis(500));
        let start = Instant::now();
        // 远超管道缓冲：短写进一部分后必须在截止内报错，不挂死宿主线程。
        let payload = vec![0u8; 256 * 1024];
        let error = client.write_all(&payload).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(
            client.read_exact(&mut [0u8; 1]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn short_writes_complete_when_server_drains_slowly() {
        // 短写成功路径：server 慢慢排空，客户端 write_all 靠多次
        // 短写把整帧写完，字节不丢不乱、共用同一截止不误超时。
        let (mut server, mut client) =
            fake_pair(&unique_name("short-write"), Duration::from_secs(10));
        let payload: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();
        let drain = std::thread::spawn(move || {
            let mut received = Vec::new();
            let mut chunk = [0u8; 1024];
            while received.len() < expected.len() {
                let read = server_retry(|| server.read(&mut chunk)).unwrap();
                if read == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                received.extend_from_slice(&chunk[..read]);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(received, expected);
        });
        client.write_all(&payload).unwrap();
        drain.join().unwrap();
    }

    #[test]
    fn half_frame_then_close_is_error_not_eof() {
        let (mut server, mut client) = fake_pair(&unique_name("half-frame"), IO_TIMEOUT);
        server_write_all(&mut server, &[1, 2]);
        drop(server);
        let error = client.read_exact(&mut [0u8; 4]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{error}");
    }

    #[test]
    fn disconnect_then_reconnect_same_name() {
        // Server 断开后同名重建：新连接照常往来，旧流不复用。
        let name = unique_name("reconnect");
        let (mut server, mut client) = fake_pair(&name, IO_TIMEOUT);
        client.write_all(b"one").unwrap();
        let mut buf = [0u8; 3];
        server_read_exact(&mut server, &mut buf);
        assert_eq!(&buf, b"one");
        drop(client);
        drop(server);

        let (mut server, mut client) = fake_pair(&name, IO_TIMEOUT);
        let echo = std::thread::spawn(move || {
            let mut buf = [0u8; 3];
            server_read_exact(&mut server, &mut buf);
            server_write_all(&mut server, &buf);
        });
        client.write_all(b"two").unwrap();
        let mut buf = [0u8; 3];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"two");
        echo.join().unwrap();
    }

    #[test]
    fn connect_missing_pipe_errors_quickly() {
        let start = Instant::now();
        assert!(connect(&unique_name("missing")).is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn connect_busy_pipe_errors_within_bound() {
        // 单实例已被占：第二次连接等一轮忙碌重试后报错，
        // 不无限等（这里在宿主 UI 线程上）。
        let name = unique_name("busy");
        let (_server, _client) = fake_pair(&name, IO_TIMEOUT);
        let start = Instant::now();
        assert!(connect(&name).is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
