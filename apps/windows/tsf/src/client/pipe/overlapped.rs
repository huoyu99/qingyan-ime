//! 以重叠 I/O 读写命名管道的流：每次操作短等一小段时间，没完成就取消并报
//! would-block，形状与非阻塞管道一致，[`DeadlineStream`](super::super::DeadlineStream)
//! 的轮询 / 总截止 / 毒化逻辑原样复用。为什么不用 `PIPE_NOWAIT` 见父模块文档。

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, RawHandle};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
    HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

/// 单次重叠读写先等这么久（毫秒）：数据到了事件立刻唤醒，不加延迟；没数据就
/// 取消这次操作、报 would-block（`ERROR_NO_DATA`）给 `DeadlineStream` 按总截止
/// 决定重试还是超时。取消后数据才到也不丢：字节还在管道缓冲里，下一次读照样拿到。
const TRANSFER_WAIT_MS: u32 = 10;

/// 单次 `WriteFile` 的上限。大于管道缓冲（生产 64 KiB）的写会挂起等对端
/// 排空，短等超时取消时可能已有部分字节进了管道缓冲、取消结果却报
/// `ERROR_OPERATION_ABORTED` 不带已传字节数；上层按「一字节没写」重发
/// 就会把已入缓冲的那段重复发送（服务端读满预期长度提前关闭，客户端
/// 尾部写撞 BrokenPipe）。把每次写切到远小于缓冲的段：段要么整体入
/// 缓冲完成、要么缓冲满时整段挂起被取消，不存在部分入缓冲却报未写。
const MAX_WRITE_CHUNK: usize = 8192;

/// 连好的命名管道客户端。底层句柄必须以 `FILE_FLAG_OVERLAPPED` 打开
/// （见 [`super::connect`]），否则每次读写都会报错。
pub struct OverlappedPipe {
    file: File,

    /// 重叠操作完成事件（手动重置，每次操作前重置）。同一时刻只有一次
    /// 操作在途（读写都在调用方线程同步走完），一个事件够用。
    event: HANDLE,
}

impl OverlappedPipe {
    pub fn new(file: File) -> io::Result<Self> {
        let event = unsafe { CreateEventW(None, true, false, None) }.map_err(win32_error)?;
        Ok(Self { file, event })
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.file.as_raw_handle())
    }

    /// 发起一次重叠读写并等它完成 / 短等超时。`start` 只负责调
    /// `ReadFile` / `WriteFile` 把操作挂上，缓冲的借用活到本函数返回
    /// （取消后也等到操作真正结束才返回，内核不会再碰缓冲）。注意：
    /// 取消后等完成这一步不受 `DeadlineStream` 总截止约束（保缓冲安全
    /// 优先，通常立即结束），所以不宣称严格的总时长上限。
    fn transfer(
        &mut self,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> io::Result<usize> {
        unsafe { ResetEvent(self.event) }.map_err(win32_error)?;
        let mut overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        match start(self.handle(), &raw mut overlapped) {
            // 立刻完成：字节数从 GetOverlappedResult 拿（发起时没给计数指针）。
            Ok(()) => self.result(&overlapped, false),
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
                match unsafe { WaitForSingleObject(self.event, TRANSFER_WAIT_MS) } {
                    WAIT_OBJECT_0 => self.result(&overlapped, false),
                    WAIT_TIMEOUT => {
                        // 取消这次操作并等它真正结束：取消与完成赛跑时
                        // 可能已经传了字节，那份结果照样有效，不能丢。
                        // CancelIoEx 失败多半是操作刚完成，结果照样可取；
                        // 无论如何都要等到操作结束才能放开缓冲借用。
                        let _ = unsafe { CancelIoEx(self.handle(), Some(&raw const overlapped)) };
                        match self.result(&overlapped, true) {
                            Ok(transferred) if transferred > 0 => Ok(transferred),
                            Ok(_) => Err(would_block()),
                            Err(error)
                                if error.raw_os_error()
                                    == Some(ERROR_OPERATION_ABORTED.0 as i32) =>
                            {
                                Err(would_block())
                            }
                            Err(error) => Err(error),
                        }
                    }
                    _ => {
                        let _ = unsafe { CancelIoEx(self.handle(), Some(&raw const overlapped)) };
                        let _ = self.result(&overlapped, true);
                        Err(io::Error::other("waiting for pipe transfer failed"))
                    }
                }
            }
            Err(error) => Err(win32_error(error)),
        }
    }

    fn result(&self, overlapped: &OVERLAPPED, wait: bool) -> io::Result<usize> {
        let mut transferred = 0u32;
        unsafe { GetOverlappedResult(self.handle(), overlapped, &raw mut transferred, wait) }
            .map_err(win32_error)?;
        Ok(transferred as usize)
    }
}

impl AsRawHandle for OverlappedPipe {
    fn as_raw_handle(&self) -> RawHandle {
        self.file.as_raw_handle()
    }
}

impl Drop for OverlappedPipe {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.event) };
    }
}

impl Read for OverlappedPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.transfer(|handle, overlapped| unsafe {
            ReadFile(handle, Some(buf), None, Some(overlapped))
        }) {
            // 对端关闭：与 std 的 File 读管道一致，报 EOF 而不是错误，
            // 帧边界分辨在 codec 那边。
            Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE.0 as i32) => Ok(0),
            result => result,
        }
    }
}

impl Write for OverlappedPipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = &buf[..buf.len().min(MAX_WRITE_CHUNK)];
        self.transfer(|handle, overlapped| unsafe {
            WriteFile(handle, Some(chunk), None, Some(overlapped))
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// would-block 的统一形状：`DeadlineStream` 认 `ERROR_NO_DATA`（232），
/// 与旧非阻塞管道没数据时的报错一致。
fn would_block() -> io::Error {
    io::Error::from_raw_os_error(ERROR_NO_DATA.0 as i32)
}

/// windows crate 的错误转回带原始 Win32 码的 `io::Error`，
/// 调用方按 kind / 码分辨（管道不存在、权限、断开）不丢信息。
fn win32_error(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(error.code().0 & 0xffff)
}
