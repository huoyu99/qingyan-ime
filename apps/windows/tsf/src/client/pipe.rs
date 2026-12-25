//! `cfg(windows)`：打开 Server 的命名管道，得到一条双工流交给 [`EngineClient`](super::EngineClient)。
//!
//! 管道名按用户与登录会话算（[`qingjian_platform::pipe`]）；连上先认对面是不是我们的 Server，
//! 认不出来按连不上处理（#699）：抢先占了管道名的别的进程拿不到按键与光标前文。

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_NO_DATA, ERROR_PIPE_BUSY, HANDLE};
use windows::Win32::System::Pipes::{
    NAMED_PIPE_MODE, PIPE_NOWAIT, PIPE_READMODE_BYTE, SetNamedPipeHandleState, WaitNamedPipeW,
};
use windows::core::HSTRING;

use qingjian_platform::pipe::{CLIENT_ACCESS, CLIENT_QOS, UserSid, pipe_name, server_is_trusted};

use crate::com::service::launch::server_exe;

/// 读写超时：Server 卡住时宿主应用 UI 线程最多等这么久，
/// 超时按连接错误处理（断开重连），不无限冻住所有挂输入法的应用。
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// 连好的命名管道（非阻塞模式 + 读写截止时间）。对端关闭时读到 EOF；
/// `flush` 是空操作（管道上 `FlushFileBuffers` 会阻塞到对端读完）。
pub struct PipeStream {
    file: File,
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            match self.file.read(buf) {
                Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA.0 as i32) => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe read timeout"));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                result => return result,
            }
        }
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            match self.file.write(buf) {
                Ok(0) if !buf.is_empty() => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "pipe write timeout",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
    // 切非阻塞：读写带截止时间，Server 卡住不冻宿主 UI 线程。
    let mode: NAMED_PIPE_MODE = PIPE_READMODE_BYTE | PIPE_NOWAIT;
    unsafe { SetNamedPipeHandleState(HANDLE(file.as_raw_handle()), Some(&mode), None, None) }
        .map_err(io::Error::other)?;
    Ok(PipeStream { file })
}

/// 打开管道。只要读 + 写数据的权限，模拟级别只给识别级（见 [`CLIENT_ACCESS`]、[`CLIENT_QOS`]）。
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
