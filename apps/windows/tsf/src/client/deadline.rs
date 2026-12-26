//! 一次调用共享一个总截止时间的字节流包装（batch50 的后续）。
//!
//! 以前 `pipe` 的读、写各起一个 2 秒截止：一问一答最坏要等写 2 秒 + 读 2 秒，
//! 宿主应用 UI 线程冻 4 秒。这里改成一次调用一个窗口：
//!
//! - 窗口在本次调用第一次读 / 写时起算，之后所有短写、帧头、帧体共用同一个截止，
//!   阻塞等待总计不超过 `timeout`；
//! - 调用边界按一问一答的形状认：读到过数据之后再写，就是下一次调用，窗口重起；
//!   只发不收的通知连着发共用窗口，但间隔再久、第一次尝试就成功的不算超时
//!   （没阻塞过 UI 线程），成功后窗口从那一刻重起；
//! - 超时或真 IO 错误后流被毒化：半帧已经可能发出去 / 读进来，帧边界对不齐，
//!   再用只会把下一帧读串。后续读 / 写立刻报 `BrokenPipe`，调用方按连接错误
//!   断开重连（`com::service::connection::disconnect`），不拿坏流重试。
//!
//! 平台无关、时钟可注入，状态机在任何平台都能测；Windows 管道只是把
//! `File` 套进来（见 [`super::pipe`]）。

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

/// `ERROR_NO_DATA`（232）：非阻塞命名管道上没数据可读 / 缓冲满写不进去时
/// Windows 报这个码。写成裸数字是为了让本模块不依赖 `windows` crate、
/// 在非 Windows 上也能编译和测试；数值以 Win32 `ERROR_NO_DATA` 为准。
const ERROR_NO_DATA: i32 = 232;

/// 没数据时轮询间隔；实际睡眠不超过离截止的剩余时间，超时不 overshoot。
const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// 给内层流加共享总截止。`C` 是时钟，生产用 [`Instant::now`]，测试注入假时钟。
pub struct DeadlineStream<S, C = fn() -> Instant> {
    inner: S,
    timeout: Duration,
    now: C,
    /// 本次调用的截止；`None` 是还没开始（或刚结束一次调用、下一次写时重起）。
    deadline: Option<Instant>,
    /// 本次调用里读到过数据：下一次写即下一次调用的开始。
    read_since_write: bool,
    /// 超时 / 真错误后置位，流不可再用，见模块文档。
    poisoned: bool,
}

impl<S> DeadlineStream<S> {
    /// 生产构造：只有 Windows 管道用（见 [`super::pipe`]）；测试走
    /// [`Self::with_clock`] 注入假时钟，非 Windows 编入 `new` 只会
    /// 在 clippy 里报 dead_code。
    #[cfg(windows)]
    pub fn new(inner: S, timeout: Duration) -> Self {
        Self::with_clock(inner, timeout, Instant::now)
    }
}

impl<S, C: Fn() -> Instant> DeadlineStream<S, C> {
    pub fn with_clock(inner: S, timeout: Duration, now: C) -> Self {
        Self {
            inner,
            timeout,
            now,
            deadline: None,
            read_since_write: false,
            poisoned: false,
        }
    }

    /// 一次读 / 写开始：写在读之后是新调用，窗口重起；窗口没起就现在起。
    fn begin(&mut self, write: bool) {
        if write && self.read_since_write {
            self.deadline = None;
            self.read_since_write = false;
        }
        if self.deadline.is_none() {
            self.deadline = Some((self.now)() + self.timeout);
        }
    }

    /// would-block 后等一拍；已过截止就毒化并报超时。
    fn wait(&mut self, what: &str) -> io::Result<()> {
        let now = (self.now)();
        let deadline = self.deadline.expect("begin 已起窗口");
        if now >= deadline {
            self.poisoned = true;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("pipe {what} timeout"),
            ));
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline - now));
        Ok(())
    }

    /// 一次尝试就成功：若成功时窗口已过期（两次调用之间隔了很久、或数据
    /// 刚好在截止后就绪），说明没在阻塞上耗过时间，窗口从现在重起，
    /// 不让下一次读一上来就误报超时。阻塞中熬过截止的在 [`Self::wait`]
    /// 里已经报了超时，走不到这里。
    fn succeeded(&mut self) {
        let now = (self.now)();
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = Some(now + self.timeout);
        }
    }

    fn check_poisoned(&self) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pipe stream is broken after an earlier timeout or error; reconnect",
            ));
        }
        Ok(())
    }
}

/// 这次失败只是「现在没数据 / 写不进去」，等一拍重试，而不是真错误。
fn would_block(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Interrupted || error.raw_os_error() == Some(ERROR_NO_DATA)
}

impl<S: Read, C: Fn() -> Instant> Read for DeadlineStream<S, C> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_poisoned()?;
        self.begin(false);
        loop {
            match self.inner.read(buf) {
                Ok(0) => {
                    // 对端关闭（帧边界 EOF 或半帧断开由 codec 分辨），原样交回。
                    self.read_since_write = true;
                    return Ok(0);
                }
                Ok(read) => {
                    self.read_since_write = true;
                    self.succeeded();
                    return Ok(read);
                }
                Err(error) if would_block(&error) => self.wait("read")?,
                Err(error) => {
                    self.poisoned = true;
                    return Err(error);
                }
            }
        }
    }
}

impl<S: Write, C: Fn() -> Instant> Write for DeadlineStream<S, C> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.check_poisoned()?;
        self.begin(true);
        loop {
            match self.inner.write(buf) {
                // 短写原样交回，`write_all` 接着写剩余部分，共用同一窗口。
                Ok(written) if written > 0 => {
                    self.succeeded();
                    return Ok(written);
                }
                // 写不进去（缓冲满）：与读的 ERROR_NO_DATA 同等对待，等到截止。
                Ok(_) => self.wait("write")?,
                Err(error) if would_block(&error) => self.wait("write")?,
                Err(error) => {
                    self.poisoned = true;
                    return Err(error);
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use super::*;

    /// 脚本化假流：每步预先排好，`NoData` 顺带推进假时钟模拟阻塞流逝。
    enum Step {
        Data(Vec<u8>),
        Wrote(usize),
        NoData,
        Interrupted,
        Eof,
        Fail,
    }

    struct Fake {
        reads: VecDeque<Step>,
        writes: VecDeque<Step>,
        clock: Rc<Cell<Instant>>,
        advance: Duration,
    }

    impl Fake {
        fn step(&mut self, steps: &mut VecDeque<Step>) -> Step {
            let step = steps.pop_front().expect("假流脚本用完");
            if matches!(step, Step::NoData) {
                self.clock.set(self.clock.get() + self.advance);
            }
            step
        }
    }

    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut reads = std::mem::take(&mut self.reads);
            let step = self.step(&mut reads);
            self.reads = reads;
            match step {
                Step::Data(data) => {
                    buf[..data.len()].copy_from_slice(&data);
                    Ok(data.len())
                }
                Step::NoData => Err(io::Error::from_raw_os_error(ERROR_NO_DATA)),
                Step::Interrupted => Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
                Step::Eof => Ok(0),
                Step::Fail => Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset")),
                Step::Wrote(_) => unreachable!("读脚本里不该有 Wrote"),
            }
        }
    }

    impl Write for Fake {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            let mut writes = std::mem::take(&mut self.writes);
            let step = self.step(&mut writes);
            self.writes = writes;
            match step {
                Step::Wrote(written) => Ok(written),
                Step::NoData => Err(io::Error::from_raw_os_error(ERROR_NO_DATA)),
                Step::Interrupted => Err(io::Error::new(io::ErrorKind::Interrupted, "eintr")),
                Step::Fail => Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset")),
                Step::Data(_) | Step::Eof => unreachable!("写脚本里不该有 Data/Eof"),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn stream(
        reads: Vec<Step>,
        writes: Vec<Step>,
    ) -> (
        DeadlineStream<Fake, impl Fn() -> Instant>,
        Rc<Cell<Instant>>,
    ) {
        let clock = Rc::new(Cell::new(Instant::now()));
        let fake = Fake {
            reads: reads.into(),
            writes: writes.into(),
            clock: clock.clone(),
            advance: Duration::from_millis(60),
        };
        let now = {
            let clock = clock.clone();
            move || clock.get()
        };
        (
            DeadlineStream::with_clock(fake, Duration::from_millis(100), now),
            clock,
        )
    }

    #[test]
    fn write_and_read_share_one_deadline() {
        // 写成功后读一直没数据：截止从写起算（100ms），
        // 两次 NoData 各耗 60ms 后超时，而不是读再单独给 100ms。
        let (mut stream, _clock) = stream(
            vec![Step::NoData, Step::NoData, Step::Data(vec![1])],
            vec![Step::Wrote(4)],
        );
        stream.write_all(&[0; 4]).unwrap();
        let error = stream.read_exact(&mut [0; 1]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn short_writes_share_the_deadline() {
        // 短写 + 写不进去轮流：窗口不因短写成功而重起。
        let (mut stream, _clock) = stream(
            vec![],
            vec![
                Step::Wrote(1),
                Step::NoData,
                Step::Wrote(1),
                Step::NoData,
                Step::Wrote(2),
            ],
        );
        let error = stream.write_all(&[0; 4]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn write_no_data_retries_within_deadline() {
        let (mut stream, _clock) = stream(vec![], vec![Step::NoData, Step::Wrote(4)]);
        stream.write_all(&[0; 4]).unwrap();
    }

    #[test]
    fn interrupted_is_retried() {
        let (mut stream, _clock) = stream(
            vec![Step::Interrupted, Step::Data(vec![7])],
            vec![Step::Interrupted, Step::Wrote(1)],
        );
        stream.write_all(&[0; 1]).unwrap();
        let mut buf = [0; 1];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [7]);
    }

    #[test]
    fn timeout_poisons_the_stream() {
        // 超时后半帧可能已在路上，流不能再用：后续读 / 写立刻 BrokenPipe，
        // 不消费假流里排好的成功步，逼调用方断开重连。
        let (mut stream, _clock) = stream(
            vec![Step::NoData, Step::NoData, Step::Data(vec![1])],
            vec![Step::Wrote(4), Step::Wrote(4)],
        );
        stream.write_all(&[0; 4]).unwrap();
        assert_eq!(
            stream.read_exact(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            stream.write_all(&[0; 4]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            stream.read_exact(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn real_error_poisons_the_stream() {
        let (mut stream, _clock) = stream(vec![Step::Data(vec![1])], vec![Step::Fail]);
        assert_eq!(
            stream.write_all(&[0; 4]).unwrap_err().kind(),
            io::ErrorKind::ConnectionReset
        );
        assert_eq!(
            stream.read_exact(&mut [0; 1]).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn next_call_gets_a_fresh_deadline() {
        // 一问一答完成后再隔很久发下一次：新窗口，不被旧截止误杀。
        let (mut stream, clock) = stream(
            vec![Step::Data(vec![1]), Step::NoData, Step::Data(vec![2])],
            vec![Step::Wrote(4), Step::Wrote(4)],
        );
        stream.write_all(&[0; 4]).unwrap();
        stream.read_exact(&mut [0; 1]).unwrap();
        clock.set(clock.get() + Duration::from_secs(10));
        stream.write_all(&[0; 4]).unwrap();
        let mut buf = [0; 1];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [2]);
    }

    #[test]
    fn idle_gap_with_ready_data_is_not_a_timeout() {
        // 只发通知、隔很久再发：第一次尝试就成功说明没阻塞过，
        // 不超时，且随后的读拿到的是重起后的窗口。
        let (mut stream, clock) = stream(
            vec![Step::NoData, Step::Data(vec![3])],
            vec![Step::Wrote(4), Step::Wrote(4)],
        );
        stream.write_all(&[0; 4]).unwrap();
        clock.set(clock.get() + Duration::from_secs(10));
        stream.write_all(&[0; 4]).unwrap();
        let mut buf = [0; 1];
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [3]);
    }

    #[test]
    fn eof_passes_through() {
        // 帧边界 EOF / 半帧断开的分辨在 codec，这里只原样交回 Ok(0)。
        let (mut stream, _clock) = stream(vec![Step::Eof], vec![Step::Wrote(4)]);
        stream.write_all(&[0; 4]).unwrap();
        assert_eq!(stream.read(&mut [0; 4]).unwrap(), 0);
    }
}
