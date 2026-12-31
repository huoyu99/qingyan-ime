//! `cfg(windows)`：打开 Server 的命名管道，得到一条双工流交给 [`EngineClient`](super::EngineClient)。
//!
//! 管道名按用户与登录会话算（[`qingjian_platform::pipe`]）；连上先认对面是不是我们的 Server，
//! 认不出来按连不上处理（#699）：抢先占了管道名的别的进程拿不到按键与光标前文。
//!
//! 非阻塞靠重叠 I/O（overlapped，勿改回 PIPE_NOWAIT），不靠 `SetNamedPipeHandleState(PIPE_NOWAIT)`：微软文档要求
//! 双工管道上那个调用的句柄有 `GENERIC_WRITE`，里面含 `FILE_APPEND_DATA`
//! （对管道即建实例权限），安全描述符不能给 AppContainer、客户端也不该要；
//! 只给最小权限时该调用的实际结果由本模块的诊断测试在 Windows 上记录
//! （返回码、两端模式、Server 首读错误与时序）。改成 `FILE_FLAG_OVERLAPPED`
//! 打开、每次读写短等后 `CancelIoEx`（见 `overlapped` 子模块），权限维持最小，
//! 总截止仍由 `DeadlineStream` 管，Server 端保持 `PIPE_WAIT` 不受影响。

mod overlapped;

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE};
use windows::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::core::HSTRING;

use qingjian_platform::pipe::{CLIENT_ACCESS, CLIENT_QOS, UserSid, pipe_name, server_is_trusted};

use super::DeadlineStream;
use crate::com::service::launch::server_exe;

pub use overlapped::OverlappedPipe;

/// 一次调用（写请求 + 读回包）的总超时：Server 卡住时宿主应用 UI 线程
/// 最多等这么久，超时按连接错误处理（断开重连），不无限冻住所有挂输入法的应用。
/// 读、写共享同一个截止，见 [`DeadlineStream`]。
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// 连好的命名管道（重叠 I/O + 共享总截止）。对端关闭时读到 EOF；
/// `flush` 是空操作（管道上 `FlushFileBuffers` 会阻塞到对端读完）。
pub type PipeStream = DeadlineStream<OverlappedPipe>;

/// 实例都被占着时等一个可用实例的超时（毫秒）与重试次数。要短：这里在应用 UI 线程上，等久了 TSF 看门狗会切走输入法。
const BUSY_WAIT_MS: u32 = 300;
const BUSY_RETRIES: u32 = 1;

/// 连本用户、本登录会话的 Server，并确认对面就是 DLL 同目录的 `qingjian-server.exe`。
pub fn connect_default() -> io::Result<PipeStream> {
    let me = UserSid::current()?;
    let expected = server_exe()
        .ok_or_else(|| io::Error::other("cannot locate qingjian-server.exe next to the DLL"))?;
    let pipe = connect(&pipe_name(&me)?)?;
    if !server_is_trusted(HANDLE(pipe.as_raw_handle()), &expected, &me) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the pipe server is not our qingjian-server",
        ));
    }
    Ok(DeadlineStream::new(pipe, IO_TIMEOUT))
}

/// 以重叠模式打开管道。只要 [`CLIENT_ACCESS`] 的最小权限，模拟级别只给识别级
/// （见 [`CLIENT_QOS`]）；非阻塞靠打开标志与 [`OverlappedPipe`]，不靠扩权限。
/// 返回的流必须经 [`OverlappedPipe`] 读写，不能把底层 `File` 当同步流用。
pub fn connect(name: &str) -> io::Result<OverlappedPipe> {
    let mut attempts = 0;
    loop {
        match OpenOptions::new()
            .access_mode(CLIENT_ACCESS)
            .security_qos_flags(CLIENT_QOS)
            .custom_flags(FILE_FLAG_OVERLAPPED.0)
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
            Ok(file) => return OverlappedPipe::new(file),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
