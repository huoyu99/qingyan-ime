//! DLL 的「引擎层」：不跑 Engine，而是连独立 Server 进程，把按键 / 上屏编排成协议消息。
//! [`EngineClient`] 泛型在任意双工字节流上，可脱离 Windows 端到端测；`cfg(windows)` 的 `pipe` 负责连管道。

// 共享总截止只套在 Windows 管道上；非 Windows 只跑它的状态机测试，
// 非 test 构建不编入，免得 unused import / dead_code 在 Linux clippy 里报红。
#[cfg(any(windows, test))]
mod deadline;
mod engine;
mod reply;
mod response;

#[cfg(windows)]
pub mod pipe;

#[cfg(windows)]
pub(crate) use deadline::DeadlineStream;
pub use engine::EngineClient;
pub use reply::KeyReply;
pub use response::{KeyResponse, ModeSyncReply};
