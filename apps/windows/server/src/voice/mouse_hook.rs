//! 右键长按说话的低级鼠标钩子（`WH_MOUSE_LL`）：Server 专用线程装钩子 + 跑消息循环，
//! Router 只经原子门控与 mpsc 通道与它打交道，回调里不做 IPC。
//!
//! 判定（纯状态机 `PressMachine`，可单测）：门控开时吞下右键按下并计时；
//! 短按（< [`LONG_PRESS_MS`]）松开就把按下 + 松开原样注入回去，上下文菜单照常；
//! 长按到点发 [`MouseVoice::Down`]、松开发 [`MouseVoice::Up`] 并吞掉松开；
//! 按下后移动超过 [`MOVE_CANCEL_PX`] 还没触发就注入按下放行后续，拖拽恢复。
//! 门控关（切走输入法 / 私密框 / 配置关掉）时右键完全不碰；按下途中门控关了，
//! 待判定的一记注入按下恢复原样，已触发的一段发 `Up` 收尾并吞掉那记松开。
//!
//! 注入的事件带魔数 `dwExtraInfo`，回调见到魔数或 `LLMHF_INJECTED` 一律放行，防自激。
//! 看门狗在钩子线程里每 5 秒查一次：装钩子失败就重试；回调心跳太久没更新
//! （钩子可能被系统静默移除）且当前没按着右键时重装。非 Windows 是空实现，接口相同。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use qingjian_platform::protocol::SessionId;

/// 长按判定阈值：按住右键超过它算说话，短于它算普通右键（菜单）。
pub const LONG_PRESS_MS: u64 = 350;

/// 按下后移动超过这个像素数还没触发，判为拖拽意图，恢复右键原样。
pub const MOVE_CANCEL_PX: i32 = 8;

/// 已触发后最长等多久松开：松开事件丢了（钩子被系统静默移除等）到点发
/// `Up` 收尾，免得录音一直开着、看门狗因「按着」永不重装钩子。
/// 录音上限 90 秒（`state::MAX_RECORDING`）+ 5 秒余量：状态机先自动收尾，
/// 这里只兜状态机也救不回的挂死，不再多挂 30 秒。
const TRIGGERED_MAX_MS: u64 = 95_000;

/// 恢复原样 / 吞松开状态最长留多久：那记松开丢了就回空闲，
/// 免得状态机永远非空闲、看门狗永不重装、下一记右键被误吞。
const STUCK_STATE_MS: u64 = 5_000;

/// 钩子线程看门狗检查间隔。
#[cfg(windows)]
const WATCHDOG_INTERVAL_MS: u64 = 5_000;

/// 回调心跳超过这个时长没更新就怀疑钩子被静默移除（空闲没鼠标事件也会误判，
/// 重装只是摘下再装上的一瞬，且只在没按着右键时做，代价可忽略）。
/// 拉长到 5 分钟：回调只在右键 / 移动消息上更新心跳（其余消息先过滤掉、
/// 不取共享状态），短了会在用户只敲键盘 / 滚轮时频繁摘装钩子。
#[cfg(windows)]
const HEARTBEAT_STALE_MS: u64 = 300_000;

/// 装钩子失败 warn 的限频间隔：看门狗每 5 秒重试一次，装不上时别刷屏；
/// 首次失败立刻报，之后每分钟至多一记，装成功后下次失败重新立刻报。
#[cfg(windows)]
const INSTALL_WARN_INTERVAL_MS: u64 = 60_000;

/// 注入事件的 `dwExtraInfo` 魔数，回调认它放行自己注入的右键。
#[cfg(windows)]
const REINJECT_MAGIC: usize = 0x5149_4E47; // "QING"，32 位 usize 也放得下

/// 待判定最长留多久：轮询每 50 ms 醒一次，正常 350 ms 就触发；
/// 超过它还没触发说明钩子线程卡过 / 松开丢了，这记按下已过期，
/// 绝不迟到开录音（真机报左键双击实际触发语音：过期 Pending
/// 被后续操作「点火」是必须堵死的路径），恢复原样放行。
const PENDING_MAX_MS: u64 = 1_500;

/// 低级鼠标钩子接管的消息（逻辑右键按下 / 松开 + 移动）。
/// 值与 Win32 `WM_*` 一致，纯函数供非 Windows 单测。
/// 非 Windows 的 lib 目标没人调用（windows_imp 被 cfg 掉），只在 test 编入，免 dead_code 报红。
#[cfg(any(windows, test))]
fn hook_message_relevant(message: u32) -> bool {
    const WM_MOUSEMOVE: u32 = 0x0200;
    const WM_RBUTTONDOWN: u32 = 0x0204;
    const WM_RBUTTONUP: u32 = 0x0205;
    matches!(message, WM_MOUSEMOVE | WM_RBUTTONDOWN | WM_RBUTTONUP)
}

/// 右键以外的按钮按下（左 / 中 / 侧键，含左键双击的第二记）：
/// 本身完全透传，但只要状态机里有一记右键待判定 / 已触发，
/// 就说明这不是「只按住右键说话」——组合键或过期残留——
/// 立即取消那一段（见 `PressMachine::on_other_button_down`），
/// 左键单击 / 双击 / 拖选 / 长按永远不产生语音事件。
/// 调用方在 windows_imp（cfg(windows)），非 Windows lib 只在 test 编入，免 dead_code。
#[cfg(any(windows, test))]
fn other_button_down(message: u32) -> bool {
    const WM_LBUTTONDOWN: u32 = 0x0201;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_MBUTTONDOWN: u32 = 0x0207;
    const WM_XBUTTONDOWN: u32 = 0x020B;
    matches!(
        message,
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    )
}

/// 钩子报给 Router 的语音触发事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseVoice {
    /// 长按到点：对这个会话开始说话，`pos` 是按下处屏幕坐标（浮窗锚点），
    /// `pressed_ago_ms` 是按下距今多久（Router 把可编辑真值年龄折回
    /// 按下那一刻判 500 ms 新鲜期）。
    Down {
        session: SessionId,
        pos: (i32, i32),
        pressed_ago_ms: u64,
    },

    /// 松开（或门控中途关掉）：这个会话收尾识别。
    Up { session: SessionId },
}

/// Router 与钩子回调共享的门控：开时带上目标会话。Router 在处理消息与每拍
/// tick 后同步，回调只读原子，不等 Router 的锁。
#[derive(Default)]
struct Gate {
    open: AtomicBool,
    session: AtomicU64,
}

impl Gate {
    fn sync(&self, session: Option<SessionId>) {
        match session {
            Some(session) => {
                // 先写会话再开门，回调看到开时会话已是新的。
                self.session.store(session.0, Ordering::Release);
                self.open.store(true, Ordering::Release);
            }
            None => self.open.store(false, Ordering::Release),
        }
    }

    fn current(&self) -> Option<u64> {
        self.open
            .load(Ordering::Acquire)
            .then(|| self.session.load(Ordering::Acquire))
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
}

/// 一记右键按下的判定状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PressState {
    /// 没按着，或这一记不归我们管。
    Idle,

    /// 按下已被吞，正在等长按到点 / 短按松开 / 移动取消。
    Pending {
        session: u64,
        pos: (i32, i32),
        since_ms: u64,
    },

    /// 长按已触发，语音进行中，等松开。
    Triggered { session: u64, since_ms: u64 },

    /// 已触发但门控中途关了、已发 `Up` 收尾：那记松开要吞掉，
    /// 免得应用收到没有按下的松开弹出菜单。
    SwallowUp { since_ms: u64 },

    /// 已注入按下恢复原样（拖拽 / 门控中途关）：后续移动与松开都放行。
    Passthrough { since_ms: u64 },
}

/// 状态机对一个事件的裁决；执行（注入 / 发通道）在状态机外。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookAction {
    /// 当前事件放行给应用。
    Pass,

    /// 当前事件吞掉。
    Swallow,

    /// 注入一记右键按下恢复原样；当前事件（移动）放行。
    /// `pos` 是原按下处：执行时光标已离它太远（异地）就不注入，
    /// 转吞松开，免得在别处凭空按下一记右键。
    ReinjectDown { pos: (i32, i32) },

    /// 注入按下 + 松开（短按补回菜单）；当前松开吞掉。
    /// 光标已离原按下处太远同样不注入（菜单不该弹在异地）。
    ReinjectDownUp { pos: (i32, i32) },

    /// 长按到点，开始说话。`since_ms` 是按下时刻。
    VoiceDown {
        session: u64,
        pos: (i32, i32),
        since_ms: u64,
    },

    /// 松开收尾；当前松开吞掉。
    VoiceUp { session: u64 },

    /// 松开时才发现已过长按阈值（轮询没来得及先触发）：按下与松开一起报。
    VoiceDownUp {
        session: u64,
        pos: (i32, i32),
        since_ms: u64,
    },

    /// 非空闲时又来一记按下：旧松开丢了。先给旧段发 `Up` 收尾
    /// （`session` 为 `None` 时旧段没触发过、无需发），新按下按
    /// `swallow_down` 吞下进新判定或放行给应用。
    OrphanUp {
        session: Option<u64>,
        swallow_down: bool,
    },
}

#[cfg_attr(not(windows), allow(dead_code))]
impl HookAction {
    /// 当前事件要不要吞掉（轮询触发的动作没有当前事件，返回值不用）。
    fn swallow(self) -> bool {
        match self {
            Self::OrphanUp { swallow_down, .. } => swallow_down,
            _ => matches!(
                self,
                Self::Swallow
                    | Self::ReinjectDownUp { .. }
                    | Self::VoiceUp { .. }
                    | Self::VoiceDownUp { .. }
            ),
        }
    }
}

/// 右键长按判定状态机。时间与门控都由调用方传入，纯逻辑可单测；
/// Windows 回调与钩子线程轮询共用同一份（`Mutex` 护着，临界区只有状态转移）。
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug)]
struct PressMachine {
    state: PressState,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl PressMachine {
    fn new() -> Self {
        Self {
            state: PressState::Idle,
        }
    }

    fn is_idle(&self) -> bool {
        self.state == PressState::Idle
    }

    /// 右键按下：门控开且空闲才吞下计时，其余放行（门控关时右键完全原样）。
    fn on_right_down(&mut self, gate: Option<u64>, pos: (i32, i32), now_ms: u64) -> HookAction {
        // 物理上右键不能连下两次：非空闲又来按下，证明旧松开丢了。
        // 旧段先收尾、新按下当新一记判定，免得新点击的松开被误归属旧段吞掉。
        let orphan = match self.state {
            PressState::Idle => None,
            PressState::Triggered { session, .. } => Some(Some(session)),
            _ => Some(None),
        };
        match gate {
            Some(session) => {
                self.state = PressState::Pending {
                    session,
                    pos,
                    since_ms: now_ms,
                };
                match orphan {
                    None => HookAction::Swallow,
                    Some(old) => HookAction::OrphanUp {
                        session: old,
                        swallow_down: true,
                    },
                }
            }
            None => {
                self.state = PressState::Idle;
                match orphan {
                    None => HookAction::Pass,
                    Some(old) => HookAction::OrphanUp {
                        session: old,
                        swallow_down: false,
                    },
                }
            }
        }
    }

    /// 右键松开：短按补注入菜单，长按收尾语音，恢复原样的一记放行。
    fn on_right_up(&mut self, now_ms: u64) -> HookAction {
        match self.state {
            PressState::Pending {
                session,
                pos,
                since_ms,
            } => {
                self.state = PressState::Idle;
                let held_ms = now_ms.saturating_sub(since_ms);
                if held_ms >= PENDING_MAX_MS {
                    // 过期残留（钩子线程卡过 / 轮询与移动都没先到）：
                    // 与 on_poll / on_move 同一口径，绝不迟到开录音；
                    // 补注入按下 + 松开恢复菜单，执行时光标异地会
                    // 转吞松开（见 execute_at），不弹异地菜单。
                    HookAction::ReinjectDownUp { pos }
                } else if held_ms >= LONG_PRESS_MS {
                    HookAction::VoiceDownUp {
                        session,
                        pos,
                        since_ms,
                    }
                } else {
                    HookAction::ReinjectDownUp { pos }
                }
            }
            PressState::Triggered { session, .. } => {
                self.state = PressState::Idle;
                HookAction::VoiceUp { session }
            }
            PressState::SwallowUp { .. } => {
                self.state = PressState::Idle;
                HookAction::Swallow
            }
            PressState::Passthrough { .. } => {
                self.state = PressState::Idle;
                HookAction::Pass
            }
            PressState::Idle => HookAction::Pass,
        }
    }

    /// 右键以外的按钮按下：待判定的一记取消判定、注入右键按下恢复
    /// 原样（组合键照常进应用，左键本身透传）；已触发的一段立刻
    /// 发 `Up` 收尾并吞掉那记右键松开。空闲 / 已恢复原样时什么
    /// 都不做——左键单击、双击、拖选、长按零语音事件。
    fn on_other_button_down(&mut self, now_ms: u64) -> HookAction {
        match self.state {
            PressState::Pending { pos, .. } => {
                self.state = PressState::Passthrough { since_ms: now_ms };
                HookAction::ReinjectDown { pos }
            }
            PressState::Triggered { session, .. } => {
                self.state = PressState::SwallowUp { since_ms: now_ms };
                HookAction::VoiceUp { session }
            }
            _ => HookAction::Pass,
        }
    }

    /// 鼠标移动：待判定期间吞掉（应用什么都不该看到）；移出阈值判拖拽，
    /// 注入按下恢复原样、当前移动放行；已过长按阈值则先触发语音。
    fn on_move(&mut self, pos: (i32, i32), now_ms: u64) -> HookAction {
        let PressState::Pending {
            session,
            pos: start,
            since_ms,
        } = self.state
        else {
            return HookAction::Pass;
        };
        if now_ms.saturating_sub(since_ms) >= PENDING_MAX_MS {
            // 过期残留：不迟到触发，注入按下恢复原样、移动放行。
            self.state = PressState::Passthrough { since_ms: now_ms };
            return HookAction::ReinjectDown { pos: start };
        }
        if now_ms.saturating_sub(since_ms) >= LONG_PRESS_MS {
            self.state = PressState::Triggered {
                session,
                since_ms: now_ms,
            };
            return HookAction::VoiceDown {
                session,
                pos: start,
                since_ms,
            };
        }
        let dx = i64::from(pos.0) - i64::from(start.0);
        let dy = i64::from(pos.1) - i64::from(start.1);
        let limit = i64::from(MOVE_CANCEL_PX);
        if dx * dx + dy * dy > limit * limit {
            self.state = PressState::Passthrough { since_ms: now_ms };
            HookAction::ReinjectDown { pos: start }
        } else {
            HookAction::Swallow
        }
    }

    /// 钩子线程轮询：长按到点触发；门控中途关了（或换了会话）把这一记收尾恢复。
    /// 生产路径直接调 `on_poll_physical` 传物理键状态，此包装只供单测。
    #[cfg(test)]
    fn on_poll(&mut self, gate: Option<u64>, now_ms: u64) -> Option<HookAction> {
        // 单测默认物理右键还按着；测松开丢失直接调 on_poll_physical 传 false。
        self.on_poll_physical(gate, now_ms, true)
    }

    /// `right_down` 是物理右键这一刻还按没按着（Windows 侧查
    /// `GetAsyncKeyState`）：吞松开 / 恢复原样状态超时时还按着
    /// 就续期，不回空闲——回空闲后那记真松开会放行给应用，
    /// 弹出没有按下的菜单，或下一记按下被误判孤儿。
    fn on_poll_physical(
        &mut self,
        gate: Option<u64>,
        now_ms: u64,
        right_down: bool,
    ) -> Option<HookAction> {
        match self.state {
            PressState::Pending {
                session,
                pos,
                since_ms,
            } => {
                if gate != Some(session) || now_ms.saturating_sub(since_ms) >= PENDING_MAX_MS {
                    // 门控关了，或这记按下已过期（钩子线程卡过 / 松开
                    // 丢了）：恢复原样，绝不迟到开录音。
                    self.state = PressState::Passthrough { since_ms: now_ms };
                    Some(HookAction::ReinjectDown { pos })
                } else if now_ms.saturating_sub(since_ms) >= LONG_PRESS_MS {
                    self.state = PressState::Triggered {
                        session,
                        since_ms: now_ms,
                    };
                    Some(HookAction::VoiceDown {
                        session,
                        pos,
                        since_ms,
                    })
                } else {
                    None
                }
            }
            PressState::Triggered { session, .. } if gate != Some(session) => {
                self.state = PressState::SwallowUp { since_ms: now_ms };
                Some(HookAction::VoiceUp { session })
            }
            // 松开丢了的兜底：已触发太久发 Up 收尾，恢复 / 吞松开太久回空闲。
            // 不拿 GetAsyncKeyState 判松开：真机按住时左右键都报没按，
            // 轮询误判会把录音掐掉 / 待判定误补菜单（2026-12-18 实测）。
            PressState::Triggered { session, since_ms }
                if now_ms.saturating_sub(since_ms) >= TRIGGERED_MAX_MS =>
            {
                self.state = PressState::SwallowUp { since_ms: now_ms };
                Some(HookAction::VoiceUp { session })
            }
            PressState::SwallowUp { since_ms } | PressState::Passthrough { since_ms }
                if now_ms.saturating_sub(since_ms) >= STUCK_STATE_MS =>
            {
                if right_down {
                    // 物理上还按着：松开没丢，只是按得久。续期等真松开。
                    self.state = match self.state {
                        PressState::SwallowUp { .. } => PressState::SwallowUp { since_ms: now_ms },
                        _ => PressState::Passthrough { since_ms: now_ms },
                    };
                    tracing::debug!("右键长按：超时但物理右键仍按着，续期等松开");
                } else {
                    tracing::warn!("右键长按：松开事件疑似丢失，状态机回空闲");
                    self.state = PressState::Idle;
                }
                None
            }
            _ => None,
        }
    }

    /// 卸载钩子：待判定的一记注入按下恢复，已触发的一段发 `Up` 收尾。
    fn on_stop(&mut self) -> Option<HookAction> {
        let action = match self.state {
            PressState::Pending { pos, .. } => Some(HookAction::ReinjectDown { pos }),
            PressState::Triggered { session, .. } => Some(HookAction::VoiceUp { session }),
            _ => None,
        };
        self.state = PressState::Idle;
        action
    }

    /// 注入恢复被异地拦截时转吞松开：那记松开吞掉，
    /// 免得应用收到没有按下的松开弹出菜单。
    fn force_swallow_up(&mut self, now_ms: u64) {
        self.state = PressState::SwallowUp { since_ms: now_ms };
    }

    /// 钩子线程下次轮询最迟等多久：待判定要赶在长按到点醒，已触发要及时
    /// 发现门控关，空闲只为看门狗与停机标志醒。
    fn next_poll_ms(&self, now_ms: u64) -> u32 {
        match self.state {
            PressState::Pending { since_ms, .. } => {
                let deadline = since_ms.saturating_add(LONG_PRESS_MS);
                deadline.saturating_sub(now_ms).clamp(1, 50) as u32
            }
            PressState::Triggered { .. } => 50,
            // 卡住状态要赶在超时点醒来回空闲。
            PressState::SwallowUp { since_ms } | PressState::Passthrough { since_ms } => {
                let deadline = since_ms.saturating_add(STUCK_STATE_MS);
                deadline.saturating_sub(now_ms).clamp(1, 1_000) as u32
            }
            _ => 1_000,
        }
    }
}

/// Router、钩子线程与回调共享的一份状态。
struct HookShared {
    gate: Gate,
    machine: Mutex<PressMachine>,

    /// 判定进行中（非空闲）：钩子线程据此决定要不要每拍轮询状态机，
    /// 免得空闲时每个鼠标移动都去抢状态机锁。
    active: AtomicBool,

    /// 语音触发事件发给 Router 的通道。
    events: Sender<MouseVoice>,

    /// 单调时钟原点，回调与轮询的时间戳都从它算毫秒。
    #[cfg(windows)]
    epoch: std::time::Instant,

    /// 回调最近一次被调用的时刻（毫秒，相对 `epoch`），看门狗判活。
    #[cfg(windows)]
    heartbeat_ms: AtomicU64,

    /// 当前钩子句柄的裸值，0 为没装上；回调 `CallNextHookEx` 与看门狗重装用。
    #[cfg(windows)]
    hook: std::sync::atomic::AtomicIsize,

    /// 钩子线程代次：每次 start 递增。启停超时 detach 后旧线程
    /// 可能与新线程短暂并存，靠代次区分谁该停、谁能清全局槽。
    #[cfg(windows)]
    generation: AtomicU64,

    /// 停机到哪一代为止：`stop_through >= 我的代次` 就退出
    /// （消息没送到也能在一秒内退出）；新一代 start 不受旧停机影响。
    #[cfg(windows)]
    stop_through: AtomicU64,

    /// 上次报装钩子失败 warn 的时刻（毫秒，相对 `epoch`）；
    /// `u64::MAX` 为没报过 / 上次装成功后已清，首次失败立刻报。
    #[cfg(windows)]
    last_install_warn_ms: AtomicU64,
}

impl HookShared {
    fn new(events: Sender<MouseVoice>) -> Self {
        Self {
            gate: Gate::default(),
            machine: Mutex::new(PressMachine::new()),
            active: AtomicBool::new(false),
            events,
            #[cfg(windows)]
            epoch: std::time::Instant::now(),
            #[cfg(windows)]
            heartbeat_ms: AtomicU64::new(0),
            #[cfg(windows)]
            hook: std::sync::atomic::AtomicIsize::new(0),
            #[cfg(windows)]
            generation: AtomicU64::new(0),
            #[cfg(windows)]
            stop_through: AtomicU64::new(0),
            #[cfg(windows)]
            last_install_warn_ms: AtomicU64::new(u64::MAX),
        }
    }

    #[cfg(windows)]
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// 在状态机锁里跑一步判定，并同步 `active` 标志。锁中毒也照常取
    /// （回调里不能 panic，状态转移本身没有会 panic 的操作）。
    #[cfg_attr(not(windows), allow(dead_code))]
    fn with_machine<R>(&self, step: impl FnOnce(&mut PressMachine) -> R) -> R {
        let mut machine = self
            .machine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = step(&mut machine);
        self.active.store(!machine.is_idle(), Ordering::Relaxed);
        result
    }

    /// 执行状态机裁决：语音事件发通道，恢复原样就注入右键。
    /// 在状态机锁外调用：注入会同步再进回调（认魔数放行），不能持锁。
    #[cfg_attr(not(windows), allow(dead_code))]
    fn execute(&self, action: HookAction) {
        self.execute_at(action, cursor_pos());
    }

    /// `cursor` 是执行这一刻的光标位置：注入恢复只在光标还在原
    /// 按下处附近时做，异地（用户已把鼠标甩到别处）不注入——
    /// `ReinjectDown` 转吞松开，短按补菜单直接放弃。
    fn execute_at(&self, action: HookAction, cursor: Option<(i32, i32)>) {
        match action {
            HookAction::Pass | HookAction::Swallow => {}
            HookAction::ReinjectDown { pos } => {
                if cursor_near(cursor, pos) && reinject_right(false) {
                    // 注入成功，应用收到按下，松开照常放行。
                } else {
                    tracing::info!(
                        ?pos,
                        ?cursor,
                        "右键恢复注入未成功（异地或注入失败），转吞松开"
                    );
                    #[cfg(windows)]
                    let now_ms = self.now_ms();
                    #[cfg(not(windows))]
                    let now_ms = 0;
                    self.with_machine(|machine| machine.force_swallow_up(now_ms));
                }
            }
            HookAction::ReinjectDownUp { pos } => {
                if cursor_near(cursor, pos) {
                    reinject_right_down_up();
                } else {
                    tracing::info!(?pos, ?cursor, "右键短按补菜单异地拦截，不注入");
                }
            }
            HookAction::VoiceDown {
                session,
                pos,
                since_ms,
            } => {
                #[cfg(windows)]
                let pressed_ago_ms = self.now_ms().saturating_sub(since_ms);
                #[cfg(not(windows))]
                let pressed_ago_ms = {
                    let _ = since_ms;
                    0
                };
                let _ = self.events.send(MouseVoice::Down {
                    session: SessionId(session),
                    pos,
                    pressed_ago_ms,
                });
            }
            HookAction::VoiceUp { session } => {
                let _ = self.events.send(MouseVoice::Up {
                    session: SessionId(session),
                });
            }
            HookAction::OrphanUp { session, .. } => {
                if let Some(session) = session {
                    let _ = self.events.send(MouseVoice::Up {
                        session: SessionId(session),
                    });
                }
            }
            HookAction::VoiceDownUp {
                session,
                pos,
                since_ms,
            } => {
                #[cfg(windows)]
                let pressed_ago_ms = self.now_ms().saturating_sub(since_ms);
                #[cfg(not(windows))]
                let pressed_ago_ms = {
                    let _ = since_ms;
                    0
                };
                let _ = self.events.send(MouseVoice::Down {
                    session: SessionId(session),
                    pos,
                    pressed_ago_ms,
                });
                let _ = self.events.send(MouseVoice::Up {
                    session: SessionId(session),
                });
            }
        }
    }
}

/// 注入恢复允许的光标漂移（像素）：按下后正常拖拽恢复时光标
/// 就在按下处附近，超过它算异地。
const REINJECT_NEAR_PX: i64 = 64;

/// 光标还在原按下处附近；量不到光标按在附近处理（不误拦恢复）。
fn cursor_near(cursor: Option<(i32, i32)>, pos: (i32, i32)) -> bool {
    match cursor {
        None => true,
        Some(cursor) => {
            let dx = i64::from(cursor.0) - i64::from(pos.0);
            let dy = i64::from(cursor.1) - i64::from(pos.1);
            dx * dx + dy * dy <= REINJECT_NEAR_PX * REINJECT_NEAR_PX
        }
    }
}

#[cfg(windows)]
fn cursor_pos() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }
        .ok()
        .map(|()| (point.x, point.y))
}

#[cfg(not(windows))]
fn cursor_pos() -> Option<(i32, i32)> {
    None
}

/// 造一记带魔数标记的右键注入事件（`up` 为假是按下）；落在当前光标处。
#[cfg(windows)]
fn right_input(up: bool) -> windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEINPUT,
    };

    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: if up {
                    MOUSEEVENTF_RIGHTUP
                } else {
                    MOUSEEVENTF_RIGHTDOWN
                },
                time: 0,
                dwExtraInfo: REINJECT_MAGIC,
            },
        },
    }
}

/// 注入一记右键按下（`up` 为假）或松开，带魔数标记；落在当前光标处。
#[cfg(windows)]
fn reinject_right(up: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};

    let sent = unsafe { SendInput(&[right_input(up)], size_of::<INPUT>() as i32) };
    if sent != 1 {
        // 管理员窗口 UIPI 拦截等：调用方转吞松开，免得应用收到
        // 没有按下的松开弹菜单。
        tracing::warn!(up, sent, "右键长按：注入恢复右键失败");
        return false;
    }
    true
}

/// 短按补回菜单：按下 + 松开一次 `SendInput` 注入，两记之间不被别的
/// 输入插队、应用收到的就是一记完整短按。
#[cfg(windows)]
fn reinject_right_down_up() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, SendInput};

    let inputs = [right_input(false), right_input(true)];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent != 2 {
        tracing::warn!(sent, "右键长按：注入恢复右键短按失败");
        if sent == 1 {
            // 只注入了按下：补一记松开，别让应用以为右键一直按着。
            reinject_right(true);
        }
    }
}

/// 非 Windows 没有钩子，注入是空操作（状态机裁决只在测试里验）。
#[cfg(not(windows))]
fn reinject_right(_up: bool) -> bool {
    true
}

#[cfg(not(windows))]
fn reinject_right_down_up() {}

/// 右键长按钩子的 Router 侧句柄：配置决定装不装，门控决定这一刻接不接管，
/// 触发事件从通道取。Router 持有一份。
pub struct MouseHook {
    shared: Arc<HookShared>,
    events: Receiver<MouseVoice>,

    /// 配置是否允许装钩子（`voice.enabled && voice.mouse_trigger`，
    /// 由 `configure_voice` 同步）；关时钩子线程不存在、门控恒关。
    enabled: bool,

    #[cfg(windows)]
    thread: Option<windows_imp::HookThread>,

    /// 上次试装钩子线程的时刻：装失败 / 线程死了时限频重试，
    /// 不等下一次配置变化才恢复（`sync_gate` 每拍都会来）。
    #[cfg(windows)]
    last_start_attempt: Option<std::time::Instant>,
}

impl Default for MouseHook {
    fn default() -> Self {
        Self::new()
    }
}

impl MouseHook {
    pub fn new() -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            shared: Arc::new(HookShared::new(sender)),
            events,
            enabled: false,
            #[cfg(windows)]
            thread: None,
            #[cfg(windows)]
            last_start_attempt: None,
        }
    }

    /// 按配置装 / 卸钩子。重复同值调用不折腾线程；装失败 / 线程死了
    /// 由 `sync_gate` 限频重试，不等下一次配置变化。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.shared.gate.sync(None);
        }
        #[cfg(windows)]
        if enabled {
            self.ensure_thread();
        } else {
            self.last_start_attempt = None;
            if let Some(thread) = self.thread.take() {
                windows_imp::stop(&self.shared, thread);
            }
        }
    }

    /// 钩子线程不在（没装上 / 已退出）就限频重起。
    #[cfg(windows)]
    fn ensure_thread(&mut self) {
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.is_finished())
        {
            if let Some(thread) = self.thread.take() {
                windows_imp::stop(&self.shared, thread);
            }
            // 线程死了也记一笔尝试时刻：秒退的线程别每拍 sync_gate 都重起。
            self.last_start_attempt = Some(std::time::Instant::now());
        }
        if self.thread.is_none()
            && self
                .last_start_attempt
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(5))
        {
            self.last_start_attempt = Some(std::time::Instant::now());
            self.thread = windows_imp::start(&self.shared);
        }
    }

    /// 同步门控：`Some(session)` 表示这一刻右键长按归这个会话，
    /// `None` 表示完全不接管。配置关着时恒关。
    pub fn sync_gate(&mut self, session: Option<SessionId>) {
        #[cfg(windows)]
        if self.enabled {
            self.ensure_thread();
        }
        let session = if self.enabled { session } else { None };
        let before = self.shared.gate.current();
        self.shared.gate.sync(session);
        let after = self.shared.gate.current();
        if before != after {
            tracing::debug!(?before, ?after, "右键长按门控变化");
        }
    }

    /// 门控这一刻开着（工人循环据此加密节拍，及时取走长按事件）。
    pub fn gate_open(&self) -> bool {
        self.enabled && self.shared.gate.is_open()
    }

    /// 取走攒下的触发事件（Router 每拍 `advance_voice` 时调）。
    pub fn drain(&mut self) -> Vec<MouseVoice> {
        self.events.try_iter().collect()
    }

    /// 当前前台窗口的进程号，查不到为 0。Router 拿它盯鼠标段录音中
    /// 前台有没有切走（切到没装青简会话的应用时没有任何消息报来）。
    pub fn foreground_pid(&self) -> u32 {
        #[cfg(windows)]
        {
            windows_imp::foreground_pid()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }
}

#[cfg(windows)]
impl Drop for MouseHook {
    fn drop(&mut self) {
        // Router 没了钩子不能留：卸载并等线程退出，免得右键被无人接收地吞掉。
        self.set_enabled(false);
    }
}

/// Windows 钩子线程与回调。回调是裸函数指针，只能经全局槽拿到共享状态；
/// 启停都限时（2 秒），超时 detach 后台 join 不阻塞 Router，
/// 旧线程靠代次退出、不清新线程的全局槽。
#[cfg(windows)]
mod windows_imp {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, HHOOK,
        LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
        PostThreadMessageW, QS_ALLINPUT, SM_SWAPBUTTON, SetWindowsHookExW, UnhookWindowsHookEx,
        WH_MOUSE_LL, WM_APP, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WindowFromPoint,
    };

    use super::{
        HEARTBEAT_STALE_MS, HookAction, HookShared, INSTALL_WARN_INTERVAL_MS, WATCHDOG_INTERVAL_MS,
    };
    use std::sync::atomic::Ordering;

    /// 停机消息（投给钩子线程的消息队列）。
    const WM_STOP: u32 = WM_APP + 0x51;

    /// 当前钩子线程的共享状态与代次，回调从这里取。
    static CURRENT: Mutex<Option<(u64, Arc<HookShared>)>> = Mutex::new(None);

    /// 启停等待上限：超时 detach，不让钩子线程卡死 Router。
    const START_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    pub(super) struct HookThread {
        id: u32,
        generation: u64,
        join: JoinHandle<()>,
    }

    impl HookThread {
        pub(super) fn is_finished(&self) -> bool {
            self.join.is_finished()
        }
    }

    /// 起钩子线程并等它建好消息队列、试装一次钩子；起不来返回 `None`
    /// （右键保持原样，配置下次开启时重试）。
    pub(super) fn start(shared: &Arc<HookShared>) -> Option<HookThread> {
        let generation = shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        *CURRENT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((generation, shared.clone()));
        let (ready_sender, ready) = std::sync::mpsc::channel();
        let thread_shared = shared.clone();
        let join = std::thread::Builder::new()
            .name("qingyan-mouse-hook".to_owned())
            .spawn(move || run(&thread_shared, generation, ready_sender));
        match join {
            Ok(join) => match ready.recv_timeout(START_STOP_TIMEOUT) {
                Ok(id) => Some(HookThread {
                    id,
                    generation,
                    join,
                }),
                Err(error) => {
                    // 超时 / 线程死了：这一代作废（停机到它为止），
                    // join detach 到后台，Router 不等。
                    tracing::warn!(%error, "右键长按：钩子线程没及时起来，右键保持原样");
                    shared.stop_through.fetch_max(generation, Ordering::AcqRel);
                    detach_join(join);
                    None
                }
            },
            Err(error) => {
                tracing::warn!(%error, "右键长按：钩子线程起不来，右键保持原样");
                let mut current = CURRENT
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if current
                    .as_ref()
                    .is_some_and(|(held, _)| *held == generation)
                {
                    *current = None;
                }
                None
            }
        }
    }

    /// 后台 join 一个钩子线程：启停超时后不阻塞 Router，
    /// 线程退出时守卫自己摘钩子、按代次清全局槽。
    fn detach_join(join: JoinHandle<()>) {
        let spawned = std::thread::Builder::new()
            .name("qingyan-mouse-hook-join".to_owned())
            .spawn(move || {
                let _ = join.join();
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "右键长按：开不了后台 join 线程，钩子线程 detach");
        }
    }

    /// 停钩子线程：先关门控与停机代次，再投消息唤醒，限时等它
    /// 收尾退出；超时 detach 后台 join，Router 不阻塞。
    pub(super) fn stop(shared: &Arc<HookShared>, thread: HookThread) {
        shared.gate.sync(None);
        shared
            .stop_through
            .fetch_max(thread.generation, Ordering::AcqRel);
        let _ = unsafe { PostThreadMessageW(thread.id, WM_STOP, WPARAM(0), LPARAM(0)) };
        let (done_sender, done) = std::sync::mpsc::channel();
        let join = thread.join;
        let spawned = std::thread::Builder::new()
            .name("qingyan-mouse-hook-join".to_owned())
            .spawn(move || {
                let _ = join.join();
                let _ = done_sender.send(());
            });
        match spawned {
            Ok(_) => {
                if done.recv_timeout(START_STOP_TIMEOUT).is_err() {
                    tracing::warn!("右键长按：钩子线程停机超时，后台继续等它退出");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "右键长按：开不了后台 join 线程，钩子线程 detach");
            }
        }
    }

    /// `run` 的清理守卫：正常停机与 panic 展开都走这里收尾——待判定的一记
    /// 恢复原样、已触发的一段发 `Up`、摘钩子、清全局槽。没有它，循环里
    /// 一 panic 钩子就留在系统里吞右键、`CURRENT` 还指着死线程的状态。
    struct RunGuard<'a> {
        shared: &'a Arc<HookShared>,
        generation: u64,
    }

    impl Drop for RunGuard<'_> {
        fn drop(&mut self) {
            let shared = self.shared;
            // 收尾动作单独兜 panic：它再 panic 也不能挡住摘钩子与清槽。
            // 状态机收尾同样只认最新一代：detach 的旧线程迟到退出
            // 不能把新线程正在判定的那一记重置掉。
            if shared.generation.load(Ordering::Acquire) == self.generation {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    if let Some(action) = shared.with_machine(|machine| machine.on_stop()) {
                        shared.execute(action);
                    }
                }));
            }
            // 只有最新一代能摘钩子句柄 / 清全局槽：detach 的旧线程
            // 迟到退出时，新线程的钩子与槽不能被它误清。
            if shared.generation.load(Ordering::Acquire) == self.generation {
                uninstall(shared);
                let mut current = CURRENT
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if current
                    .as_ref()
                    .is_some_and(|(held, _)| *held == self.generation)
                {
                    *current = None;
                }
            }
        }
    }

    /// 钩子线程主体：装钩子，消息循环里轮询长按到点与门控变化，看门狗保活。
    fn run(shared: &Arc<HookShared>, generation: u64, ready: std::sync::mpsc::Sender<u32>) {
        let _guard = RunGuard { shared, generation };
        // 先摸一下消息队列，之后 PostThreadMessage 才投得进来。
        let mut msg = MSG::default();
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
        install(shared, false);
        let _ = ready.send(unsafe { GetCurrentThreadId() });

        let mut last_watchdog_ms = shared.now_ms();
        loop {
            let timeout = shared.with_machine(|machine| machine.next_poll_ms(shared.now_ms()));
            // 等消息或超时：低级钩子回调靠本线程取消息时被系统调用，
            // 这一等一取就是回调的泵；超时醒来判长按到点。
            let _ = unsafe { MsgWaitForMultipleObjects(None, false, timeout, QS_ALLINPUT) };
            let mut stopping = shared.stop_through.load(Ordering::Acquire) >= generation;
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_STOP || msg.message == WM_QUIT {
                    stopping = true;
                }
            }
            if stopping {
                break;
            }
            let now_ms = shared.now_ms();
            if shared.active.load(Ordering::Relaxed)
                && let Some(action) = shared.with_machine(|machine| {
                    machine.on_poll_physical(shared.gate.current(), now_ms, right_button_down())
                })
            {
                shared.execute(action);
            }
            if now_ms.saturating_sub(last_watchdog_ms) >= WATCHDOG_INTERVAL_MS {
                last_watchdog_ms = now_ms;
                watchdog(shared, now_ms);
            }
        }
        // 收尾（恢复待判定 / 发 Up / 摘钩子 / 清全局槽）由 RunGuard 的 Drop 做。
    }

    /// 装上低级鼠标钩子；失败记日志留给看门狗重试，右键在此期间保持原样。
    /// `quiet` 时成功只记 debug：看门狗空闲重装别刷 info 日志。
    /// 失败 warn 限频（见 `INSTALL_WARN_INTERVAL_MS`）：看门狗每 5 秒重试，
    /// 一直装不上时不刷屏。
    fn install(shared: &Arc<HookShared>, quiet: bool) {
        let module = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        match unsafe {
            SetWindowsHookExW(
                WH_MOUSE_LL,
                Some(hook_proc),
                Some(HINSTANCE::from(module)),
                0,
            )
        } {
            Ok(hook) => {
                shared.hook.store(hook.0 as isize, Ordering::Release);
                // 装成功清限频：下次失败是新故障，立刻报。
                shared
                    .last_install_warn_ms
                    .store(u64::MAX, Ordering::Relaxed);
                shared
                    .heartbeat_ms
                    .store(shared.now_ms(), Ordering::Relaxed);
                if quiet {
                    tracing::debug!("右键长按：鼠标钩子已重装");
                } else {
                    tracing::info!("右键长按：鼠标钩子已装");
                }
            }
            Err(error) => {
                shared.hook.store(0, Ordering::Release);
                let now_ms = shared.now_ms();
                let last_warn_ms = shared.last_install_warn_ms.load(Ordering::Relaxed);
                if last_warn_ms == u64::MAX
                    || now_ms.saturating_sub(last_warn_ms) >= INSTALL_WARN_INTERVAL_MS
                {
                    shared.last_install_warn_ms.store(now_ms, Ordering::Relaxed);
                    tracing::warn!(%error, "右键长按：装鼠标钩子失败，看门狗会重试");
                }
            }
        }
    }

    fn uninstall(shared: &Arc<HookShared>) {
        let raw = shared.hook.swap(0, Ordering::AcqRel);
        if raw != 0 {
            let _ = unsafe { UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void)) };
        }
    }

    /// 看门狗：没装上就重试；心跳太久没更新疑似被系统静默移除就重装。
    /// 按着右键期间不折腾，免得松开落进摘装的空档把语音挂住。
    fn watchdog(shared: &Arc<HookShared>, now_ms: u64) {
        if shared.active.load(Ordering::Relaxed) {
            return;
        }
        if shared.hook.load(Ordering::Acquire) == 0 {
            install(shared, true);
        } else if now_ms.saturating_sub(shared.heartbeat_ms.load(Ordering::Relaxed))
            > HEARTBEAT_STALE_MS
        {
            tracing::debug!("右键长按：钩子心跳超时，重装");
            uninstall(shared);
            install(shared, true);
        }
    }

    /// 低级鼠标钩子回调：只读原子门控与状态机，不做 IPC；注入恢复在锁外做。
    /// panic 不能越过 FFI，兜住后放行这一记。
    unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // 先过滤消息类型再取 CURRENT：低级钩子在全系统鼠标路径上，滚轮等
        // 无关消息不该为我们抢一次全局锁 + 克隆 Arc。心跳也只在关心的
        // 消息上更新（配合拉长到 5 分钟的过期判定）。其它按钮按下只在
        // 状态机活跃时才进判定（取消待判定 / 已触发段，本身透传）。
        if code < 0
            || !(super::hook_message_relevant(wparam.0 as u32)
                || super::other_button_down(wparam.0 as u32))
        {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
        let shared = CURRENT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|(_, shared)| shared.clone());
        let Some(shared) = shared else {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        };
        shared
            .heartbeat_ms
            .store(shared.now_ms(), Ordering::Relaxed);
        let swallow = catch_unwind(AssertUnwindSafe(|| {
            handle_event(&shared, wparam.0 as u32, lparam)
        }))
        .unwrap_or(false);
        if swallow {
            LRESULT(1)
        } else {
            let raw = shared.hook.load(Ordering::Acquire);
            let hook = (raw != 0).then_some(HHOOK(raw as *mut core::ffi::c_void));
            unsafe { CallNextHookEx(hook, code, wparam, lparam) }
        }
    }

    /// 物理右键这一刻还按没按着（`GetAsyncKeyState` 高位）。
    fn right_button_down() -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
        };
        // 左右键互换（左手模式）时物理右键报在 VK_LBUTTON 上，
        // 只查 VK_RBUTTON 会误判已松开把录音掐掉（真机）。任一按着都算。
        unsafe {
            GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0
                || GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
        }
    }

    /// 当前前台窗口的进程号，查不到为 0。
    pub(super) fn foreground_pid() -> u32 {
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.is_invalid() {
            return 0;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) };
        pid
    }

    /// 指针落点窗口与前台窗口是不是同一进程（本进程窗口也算）。
    fn pointer_over_foreground(pos: (i32, i32)) -> bool {
        let point = POINT { x: pos.0, y: pos.1 };
        let under = unsafe { WindowFromPoint(point) };
        if under.is_invalid() {
            return false;
        }
        let mut under_pid = 0u32;
        unsafe { GetWindowThreadProcessId(under, Some(&mut under_pid)) };
        if under_pid == std::process::id() {
            return true;
        }
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.is_invalid() {
            return false;
        }
        let mut foreground_pid = 0u32;
        unsafe { GetWindowThreadProcessId(foreground, Some(&mut foreground_pid)) };
        under_pid != 0 && under_pid == foreground_pid
    }

    /// 处理一个鼠标事件，返回要不要吞掉。自己注入的与别人注入的一律放行。
    fn handle_event(shared: &Arc<HookShared>, message: u32, lparam: LPARAM) -> bool {
        if super::other_button_down(message) {
            // 左 / 中 / 侧键按下本身透传；状态机活跃时取消那一段
            // （组合键或过期残留），空闲时零动作、零语音事件。
            if !shared.active.load(Ordering::Relaxed) {
                return false;
            }
            let info = lparam.0 as *const MSLLHOOKSTRUCT;
            if info.is_null() {
                return false;
            }
            let info = unsafe { &*info };
            if info.flags & LLMHF_INJECTED != 0 || info.dwExtraInfo == super::REINJECT_MAGIC {
                return false;
            }
            let now_ms = shared.now_ms();
            let action = shared.with_machine(|machine| machine.on_other_button_down(now_ms));
            if action != HookAction::Pass {
                tracing::info!(
                    message = format_args!("{message:#x}"),
                    "other mouse button pressed: cancelling right-button voice press"
                );
            }
            shared.execute(action);
            return false;
        }
        if !super::hook_message_relevant(message) {
            return false;
        }
        let info = lparam.0 as *const MSLLHOOKSTRUCT;
        if info.is_null() {
            return false;
        }
        let info = unsafe { &*info };
        if info.flags & LLMHF_INJECTED != 0 || info.dwExtraInfo == super::REINJECT_MAGIC {
            return false;
        }
        // 快路径：判定没在进行时移动 / 松开 / 门控关的按下直接放行，
        // 不抢状态机锁（低级钩子在全系统鼠标路径上，移动事件最密）。
        if !shared.active.load(Ordering::Relaxed)
            && (message != WM_RBUTTONDOWN || shared.gate.current().is_none())
        {
            return false;
        }
        let pos = (info.pt.x, info.pt.y);
        // 门控只认焦点会话，指针落点也得在前台应用上：光标在 A 输入框、
        // 鼠标却在 B 窗口 / 桌面上右键长按，不接管，放行给 B 出菜单，
        // 别为 A 开录、文本落回 A。本进程窗口（候选窗 / 状态条）放行接管。
        // 查不到落点窗口时按不接管处理（菜单照常，宁可不录不误录）。
        if message == WM_RBUTTONDOWN
            && !shared.active.load(Ordering::Relaxed)
            && !pointer_over_foreground(pos)
        {
            return false;
        }
        let now_ms = shared.now_ms();
        if message == WM_RBUTTONDOWN {
            // 定位左键误触发报告：记逻辑右键按下被接管的时刻与主按钮
            // 交换状态（交换时物理左键报逻辑右键）。不记坐标外的内容。
            tracing::debug!(
                now_ms,
                swap_button = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0,
                gate = shared.gate.current(),
                "右键长按：逻辑右键按下进判定"
            );
        }
        let action = shared.with_machine(|machine| match message {
            WM_RBUTTONDOWN => machine.on_right_down(shared.gate.current(), pos, now_ms),
            WM_RBUTTONUP => machine.on_right_up(now_ms),
            _ => machine.on_move(pos, now_ms),
        });
        let swallow = action.swallow();
        shared.execute(action);
        swallow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: u64 = 7;
    const POS: (i32, i32) = (100, 200);

    fn pending() -> PressMachine {
        let mut machine = PressMachine::new();
        assert_eq!(
            machine.on_right_down(Some(SESSION), POS, 1_000),
            HookAction::Swallow
        );
        machine
    }

    #[test]
    fn left_button_messages_never_enter_voice_machine() {
        // WM_LBUTTONDOWN / UP / DBLCLK 与滚轮：完全透传，不产生语音事件。
        for message in [0x0201, 0x0202, 0x0203, 0x020A] {
            assert!(!hook_message_relevant(message), "{message:#x}");
        }
        // 逻辑右键按下 / 松开 / 移动才进判定。
        for message in [0x0200, 0x0204, 0x0205] {
            assert!(hook_message_relevant(message), "{message:#x}");
        }
    }

    #[test]
    fn other_button_down_cancels_pending_and_triggered() {
        // 左键按下（双击第一记）时有右键待判定：取消判定、恢复
        // 右键原样，之后轮询到点绝不触发语音。
        let mut machine = pending();
        assert_eq!(
            machine.on_other_button_down(1_100),
            HookAction::ReinjectDown { pos: POS }
        );
        assert_eq!(machine.on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS), None);
        assert_eq!(machine.on_right_up(1_500), HookAction::Pass);
        assert!(machine.is_idle());

        // 已触发录音中左键按下：立刻收尾，右键松开吞掉不出菜单。
        let mut machine = pending();
        assert!(matches!(
            machine.on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS),
            Some(HookAction::VoiceDown { .. })
        ));
        assert_eq!(
            machine.on_other_button_down(1_500),
            HookAction::VoiceUp { session: SESSION }
        );
        assert_eq!(machine.on_right_up(1_600), HookAction::Swallow);
        assert!(machine.is_idle());

        // 空闲时左键单击 / 双击：零动作。
        let mut machine = PressMachine::new();
        assert_eq!(machine.on_other_button_down(0), HookAction::Pass);
        assert_eq!(machine.on_other_button_down(200), HookAction::Pass);
        assert!(machine.is_idle());
        for message in [0x0201, 0x0203, 0x0207, 0x020B] {
            assert!(other_button_down(message), "{message:#x}");
            assert!(!hook_message_relevant(message), "{message:#x}");
        }
    }

    #[test]
    fn stale_pending_never_triggers_voice_late() {
        // 钩子线程卡过 / 松开丢了：过期 Pending 轮询与移动都不
        // 迟到开录音，恢复原样放行。
        let mut machine = pending();
        assert_eq!(
            machine.on_poll(Some(SESSION), 1_000 + PENDING_MAX_MS),
            Some(HookAction::ReinjectDown { pos: POS })
        );
        assert_eq!(machine.on_right_up(3_000), HookAction::Pass);

        let mut machine = pending();
        assert_eq!(
            machine.on_move(POS, 1_000 + PENDING_MAX_MS),
            HookAction::ReinjectDown { pos: POS }
        );
    }

    #[test]
    fn stale_pending_release_never_triggers_voice_late() {
        // 钩子线程卡 > PENDING_MAX_MS 后才松开、轮询与移动都没
        // 先处理：松开路径同样不迟到开录音，补注入按下 + 松开
        // 恢复菜单（异地拦截在执行层），状态回空闲。
        let mut machine = pending();
        let action = machine.on_right_up(1_000 + PENDING_MAX_MS);
        assert_eq!(action, HookAction::ReinjectDownUp { pos: POS });
        assert!(action.swallow());
        assert!(machine.is_idle());

        // 过期前一毫秒仍是正常长按收尾，不被过期分支误伤。
        let mut machine = pending();
        assert_eq!(
            machine.on_right_up(1_000 + PENDING_MAX_MS - 1),
            HookAction::VoiceDownUp {
                session: SESSION,
                pos: POS,
                since_ms: 1_000
            }
        );
        assert!(machine.is_idle());
    }

    #[test]
    fn gate_closed_right_click_passes_through() {
        let mut machine = PressMachine::new();
        assert_eq!(machine.on_right_down(None, POS, 0), HookAction::Pass);
        assert_eq!(machine.on_right_up(10), HookAction::Pass);
        assert!(machine.is_idle());
    }

    #[test]
    fn short_press_reinjects_down_and_up_for_the_menu() {
        let mut machine = pending();
        assert_eq!(
            machine.on_right_up(1_000 + LONG_PRESS_MS - 1),
            HookAction::ReinjectDownUp { pos: POS }
        );
        assert!(machine.is_idle());
    }

    #[test]
    fn long_press_triggers_on_poll_and_release_ends_voice() {
        let mut machine = pending();
        assert_eq!(
            machine.on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS - 1),
            None
        );
        assert_eq!(
            machine.on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS),
            Some(HookAction::VoiceDown {
                session: SESSION,
                pos: POS,
                since_ms: 1_000
            })
        );
        // 触发后轮询不再重复报，移动放行，松开收尾并吞掉松开
        assert_eq!(machine.on_poll(Some(SESSION), 2_000), None);
        assert_eq!(machine.on_move((300, 300), 2_000), HookAction::Pass);
        let up = machine.on_right_up(2_100);
        assert_eq!(up, HookAction::VoiceUp { session: SESSION });
        assert!(up.swallow());
        assert!(machine.is_idle());
    }

    #[test]
    fn release_past_threshold_before_poll_reports_down_and_up() {
        let mut machine = pending();
        assert_eq!(
            machine.on_right_up(1_000 + LONG_PRESS_MS),
            HookAction::VoiceDownUp {
                session: SESSION,
                pos: POS,
                since_ms: 1_000
            }
        );
        assert!(machine.is_idle());
    }

    #[test]
    fn move_beyond_threshold_cancels_into_drag() {
        let mut machine = pending();
        // 阈值内移动吞掉，仍在判定
        assert_eq!(
            machine.on_move((POS.0 + MOVE_CANCEL_PX, POS.1), 1_100),
            HookAction::Swallow
        );
        // 超出阈值：注入按下恢复拖拽，当前移动与之后的松开都放行
        let action = machine.on_move((POS.0 + MOVE_CANCEL_PX + 1, POS.1), 1_120);
        assert_eq!(action, HookAction::ReinjectDown { pos: POS });
        assert!(!action.swallow());
        assert_eq!(machine.on_move((400, 400), 1_200), HookAction::Pass);
        assert_eq!(machine.on_right_up(1_300), HookAction::Pass);
        assert!(machine.is_idle());
    }

    #[test]
    fn move_after_threshold_triggers_instead_of_cancelling() {
        let mut machine = pending();
        assert_eq!(
            machine.on_move((400, 400), 1_000 + LONG_PRESS_MS),
            HookAction::VoiceDown {
                session: SESSION,
                pos: POS,
                since_ms: 1_000
            }
        );
    }

    #[test]
    fn gate_closing_mid_press_restores_or_ends_voice() {
        // 待判定中门控关：注入按下恢复，后续松开放行（菜单照常）
        let mut machine = pending();
        assert_eq!(
            machine.on_poll(None, 1_100),
            Some(HookAction::ReinjectDown { pos: POS })
        );
        assert_eq!(machine.on_right_up(1_200), HookAction::Pass);

        // 已触发后门控关：发 Up 收尾，那记松开吞掉
        let mut machine = pending();
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        assert_eq!(
            machine.on_poll(None, 1_500),
            Some(HookAction::VoiceUp { session: SESSION })
        );
        assert_eq!(machine.on_right_up(1_600), HookAction::Swallow);
        assert!(machine.is_idle());

        // 换了会话同样按门控关处理
        let mut machine = pending();
        assert_eq!(
            machine.on_poll(Some(SESSION + 1), 1_100),
            Some(HookAction::ReinjectDown { pos: POS })
        );
    }

    #[test]
    fn stop_restores_pending_and_ends_triggered() {
        let mut machine = pending();
        assert_eq!(
            machine.on_stop(),
            Some(HookAction::ReinjectDown { pos: POS })
        );
        assert!(machine.is_idle());

        let mut machine = pending();
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        assert_eq!(
            machine.on_stop(),
            Some(HookAction::VoiceUp { session: SESSION })
        );
        assert_eq!(machine.on_stop(), None);
    }

    #[test]
    fn second_down_while_pending_recovers_as_orphan() {
        // Pending 中又来一记按下：旧松开丢了。旧段没触发过、无需发 Up，
        // 新按下吞下进新判定（OrphanUp），免得新松开被误归属旧段。
        let mut machine = pending();
        let action = machine.on_right_down(Some(SESSION), POS, 1_050);
        assert_eq!(
            action,
            HookAction::OrphanUp {
                session: None,
                swallow_down: true
            }
        );
        assert!(action.swallow());
        // 新一记短按松开照常补注入菜单
        assert_eq!(
            machine.on_right_up(1_150),
            HookAction::ReinjectDownUp { pos: POS }
        );
    }

    #[test]
    fn stuck_states_time_out_back_to_idle() {
        // 拖拽恢复后松开丢了：超时回空闲，下一记右键照常判定
        let mut machine = pending();
        assert_eq!(
            machine.on_move((POS.0 + MOVE_CANCEL_PX + 1, POS.1), 1_100),
            HookAction::ReinjectDown { pos: POS }
        );
        assert_eq!(
            machine.on_poll(Some(SESSION), 1_100 + STUCK_STATE_MS - 1),
            None
        );
        assert!(!machine.is_idle());
        assert_eq!(
            machine.on_poll_physical(Some(SESSION), 1_100 + STUCK_STATE_MS, false),
            None
        );
        assert!(machine.is_idle());

        // 已触发后松开丢了：到上限发 Up 收尾，再超时回空闲
        let mut machine = pending();
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        let triggered_at = 1_000 + LONG_PRESS_MS;
        assert_eq!(
            machine.on_poll(Some(SESSION), triggered_at + TRIGGERED_MAX_MS),
            Some(HookAction::VoiceUp { session: SESSION })
        );
        assert_eq!(
            machine.on_poll_physical(
                Some(SESSION),
                triggered_at + TRIGGERED_MAX_MS + STUCK_STATE_MS,
                false
            ),
            None
        );
        assert!(machine.is_idle());
    }

    #[test]
    fn new_down_recovers_orphaned_press() {
        // 已触发后松开丢了，又来一记按下：旧段发 Up、新按下进新判定
        let mut machine = pending();
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        let action = machine.on_right_down(Some(SESSION), POS, 5_000);
        assert_eq!(
            action,
            HookAction::OrphanUp {
                session: Some(SESSION),
                swallow_down: true
            }
        );
        assert!(action.swallow());
        assert_eq!(
            machine.on_right_up(5_100),
            HookAction::ReinjectDownUp { pos: POS }
        );

        // 门控关时孤儿按下：旧段发 Up、新按下放行给应用
        let mut machine = pending();
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        let action = machine.on_right_down(None, POS, 5_000);
        assert_eq!(
            action,
            HookAction::OrphanUp {
                session: Some(SESSION),
                swallow_down: false
            }
        );
        assert!(!action.swallow());
        assert!(machine.is_idle());
    }

    #[test]
    fn poll_cadence_tightens_while_pressing() {
        let mut machine = PressMachine::new();
        assert_eq!(machine.next_poll_ms(0), 1_000);
        machine = pending();
        // 刚按下：50 ms 一查门控，长按到点前最后一查正好落在到点
        assert_eq!(machine.next_poll_ms(1_000), 50);
        assert_eq!(machine.next_poll_ms(1_000 + LONG_PRESS_MS - 10), 10);
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        assert_eq!(machine.next_poll_ms(2_000), 50);
    }

    #[test]
    fn swallow_up_timeout_renews_while_physically_held() {
        let mut machine = pending();
        assert!(
            machine
                .on_poll(Some(SESSION), 1_000 + LONG_PRESS_MS)
                .is_some()
        );
        // 门控关进吞松开，超时但物理右键仍按着：续期不回空闲，
        // 真松开仍被吞（不弹没有按下的菜单）。
        assert_eq!(
            machine.on_poll(None, 1_500),
            Some(HookAction::VoiceUp { session: SESSION })
        );
        assert_eq!(
            machine.on_poll_physical(None, 1_500 + STUCK_STATE_MS, true),
            None
        );
        assert!(!machine.is_idle());
        assert_eq!(machine.on_right_up(9_000), HookAction::Swallow);
        assert!(machine.is_idle());
    }

    #[test]
    fn reinject_only_near_original_press() {
        assert!(cursor_near(Some(POS), POS));
        assert!(cursor_near(Some((POS.0 + 64, POS.1)), POS));
        assert!(!cursor_near(Some((POS.0 + 65, POS.1)), POS));
        assert!(cursor_near(None, POS));
    }

    #[test]
    fn gate_sync_roundtrip() {
        let gate = Gate::default();
        assert_eq!(gate.current(), None);
        gate.sync(Some(SessionId(SESSION)));
        assert_eq!(gate.current(), Some(SESSION));
        assert!(gate.is_open());
        gate.sync(None);
        assert_eq!(gate.current(), None);
        assert!(!gate.is_open());
    }

    // Windows 上 set_enabled(true) 会真装全局钩子，测试里不碰；门控逻辑由上面的 Gate 测试覆盖。
    #[cfg(not(windows))]
    #[test]
    fn disabled_hook_never_opens_gate() {
        let mut hook = MouseHook::new();
        hook.sync_gate(Some(SessionId(SESSION)));
        assert!(!hook.gate_open());
        hook.set_enabled(true);
        hook.sync_gate(Some(SessionId(SESSION)));
        assert!(hook.gate_open());
        hook.set_enabled(false);
        assert!(!hook.gate_open());
        assert!(hook.drain().is_empty());
    }
}
