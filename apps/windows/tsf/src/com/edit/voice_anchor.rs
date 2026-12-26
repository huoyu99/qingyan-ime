//! 语音提示浮窗贴光标：触发时先按旧路报 Server 开录音（键盘退到组句锚点 /
//! 鼠标处、右键退到按下处，保证录音即时），再请求一个异步只读编辑会话量
//! 插入点矩形，量到后补发一记 `anchor_only` 的光标矩形，Server 只更新浮窗
//! 锚点。键盘触发在击键 sink 里请求；右键长按触发在 Server，下发的
//! `voice_active` 跳变到 DLL 时在 `apply_input_settings` 里请求，统一贴光标。
//!
//! 补发带 `anchor_only`：这一段已经结束时 Server 直接丢弃，不会重开录音；
//! 会话里再查一次语音态，已结束就不发，省一记无用消息。

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::UI::TextServices::{
    ITfContext, ITfEditSession, ITfEditSession_Impl, ITfRange, TF_ANCHOR_END, TF_ANCHOR_START,
    TF_ES_READ,
};
use windows::core::{Error, Result, implement};

use super::anchor::caret_rect;
use super::surrounding::{ProbeReading, ScopeProbe, context_probe};
use crate::com::composition::Shared;
use crate::com::log::log;
use crate::com::service::SharedClient;

thread_local! {
    /// 最近一次私密探针记录。身份（`identity`）在同一上下文内
    /// 靠输入作用域属性跨度区分字段：跨度变了（普通框点进密码框
    /// 或另一个普通框）身份递增，`field_grade` 的代次随之变化，
    /// Server 立刻作废旧字段的录音与迟到文本。两边都拿不到跨度
    /// 时身份只认上下文——不支持作用域属性且不给跨度的应用里
    /// 同上下文切字段只能靠禁键盘 / 私密翻转信号，这是已知残留。
    static PRIVACY_PROBE: RefCell<Option<ProbeRecord>> = const { RefCell::new(None) };

    /// Server 自报的协议版本（`InputSettings.server_protocol`，每拍 SyncMode
    /// 更新）；老 Server 不带读成 0。锚点补发只在 >= 13 时发，见
    /// [`request_voice_anchor`]。
    static SERVER_PROTOCOL: Cell<u32> = const { Cell::new(0) };
}

struct ProbeRecord {
    context_raw: isize,

    at: Instant,

    outcome: ScopeProbe,

    identity: u64,

    span: Option<ITfRange>,
}

/// 探针记录的只读快照：结论、字段身份、查完至今时长。
/// 新鲜期由调用方判（门控 700 ms、组句中信最后一次结论），
/// 时长还给调用方提前刷新用：只在过期后才重查会让上报在
/// 真假间按拍抖动，必须过期前就续查。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeSnapshot {
    pub(crate) outcome: ScopeProbe,

    pub(crate) identity: u64,

    pub(crate) age: Duration,
}

/// 记下 Server 自报的协议版本（`apply_input_settings` 每拍调）。
pub(crate) fn note_server_protocol(version: u32) {
    SERVER_PROTOCOL.with(|slot| slot.set(version));
}

/// 这个上下文最近一次探针的快照；没查过 / 换了上下文为 `None`。
pub(crate) fn privacy_probe_snapshot(context: &ITfContext) -> Option<ProbeSnapshot> {
    use windows::core::Interface;
    let raw = context.as_raw() as isize;
    PRIVACY_PROBE.with(|slot| {
        slot.borrow().as_ref().and_then(|record| {
            (record.context_raw == raw).then(|| ProbeSnapshot {
                outcome: record.outcome,
                identity: record.identity,
                age: record.at.elapsed(),
            })
        })
    })
}

/// 落一次探针读数并算字段身份：同上下文且作用域跨度两端都
/// 相等（或两边都拿不到跨度）是同一字段，身份不变；跨度
/// 不同、比较失败、换上下文都递增身份——迟到探针只要查的是
/// 新字段，旧身份随即失效，不等结论翻转。
fn note_privacy_probe(context: &ITfContext, ec: u32, reading: ProbeReading) {
    use windows::core::Interface;
    let raw = context.as_raw() as isize;
    PRIVACY_PROBE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let identity = match slot.as_ref() {
            Some(prev) if prev.context_raw == raw && same_span(ec, &prev.span, &reading.span) => {
                prev.identity
            }
            Some(prev) => prev.identity + 1,
            None => 1,
        };
        *slot = Some(ProbeRecord {
            context_raw: raw,
            at: Instant::now(),
            outcome: reading.outcome,
            identity,
            span: reading.span,
        });
    });
}

/// 两个作用域跨度是不是同一字段：两端都相等才算；任一比较
/// 失败按不同处理（身份递增、fail-closed）。两边都拿不到
/// 跨度时只能认上下文，算同一字段（残留见探针记录注释）。
fn same_span(ec: u32, prev: &Option<ITfRange>, next: &Option<ITfRange>) -> bool {
    match (prev, next) {
        (Some(prev), Some(next)) => {
            let start = unsafe { prev.IsEqualStart(ec, next, TF_ANCHOR_START) };
            let end = unsafe { prev.IsEqualEnd(ec, next, TF_ANCHOR_END) };
            matches!(start, Ok(equal) if equal.as_bool())
                && matches!(end, Ok(equal) if equal.as_bool())
        }
        (None, None) => true,
        _ => false,
    }
}

/// 把探针查到的私密状态落到共享状态并报 Server（变了才真发，客户端去重）。
/// 录音中查出私密，Server 收到 `Privacy` 立刻作废这一段、结果丢弃。
/// 不能按共享状态去重：别处（禁键盘判定）会先把共享状态置真却没报
/// Server，这里再按同值早退，取消信号就永远发不出去、录音继续。
/// 去重只认客户端记的「已报给 Server 的值」，发送失败也不更新，
/// 下一拍探针同值重试。
fn apply_privacy(shared: &Shared, engine: &SharedClient, private: bool) {
    let changed = shared.is_private() != private;
    shared.set_private(private);
    if changed {
        log(&format!("privacy probe: private={private}, reporting"));
    }
    if let Ok(mut guard) = engine.try_borrow_mut()
        && let Some(client) = guard.as_mut()
        && let Err(error) = client.set_private(private)
    {
        log(&format!("报私密状态失败: {error}"));
    }
}

/// 探针结论落共享私密状态：确知私密置真、确知普通清假；
/// 不支持 / 未知不改现有判定（查不到不能把已知的私密清掉，
/// 语音门控另按结论本身 fail-closed，不靠这个布尔放行）。
fn apply_probe_outcome(shared: &Shared, engine: &SharedClient, outcome: ScopeProbe) {
    match outcome {
        ScopeProbe::Private => apply_privacy(shared, engine, true),
        ScopeProbe::Ordinary => apply_privacy(shared, engine, false),
        ScopeProbe::Unsupported | ScopeProbe::Unknown => {}
    }
}

/// 一次性的只读会话：现查输入作用域私密不私密（`IS_PASSWORD` / `IS_PRIVATE`
/// 等），刷新共享状态并报 Server。门控上报、触发前、录音中 Poll 都靠它
/// 把陈旧私密判定刷掉；不支持 / 未知只记探针结论与身份，不改现有私密判定。
#[implement(ITfEditSession)]
pub(crate) struct PrivacyProbeSession {
    context: ITfContext,
    engine: SharedClient,
    shared: Rc<Shared>,
}

impl ITfEditSession_Impl for PrivacyProbeSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let reading = context_probe(&self.context, ec);
            log(&format!("privacy probe: result={:?}", reading.outcome));
            let outcome = reading.outcome;
            note_privacy_probe(&self.context, ec, reading);
            apply_probe_outcome(&self.shared, &self.engine, outcome);
        }));
        match result {
            Ok(()) => Ok(()),
            Err(_) => {
                log("私密探针会话 panic（已兜住）");
                Err(Error::from(E_FAIL))
            }
        }
    }
}

/// 请求一个异步只读会话现查私密。`Ok` 只说明已受理，结果落到探针记录与
/// 共享状态；受理失败调用方按「没查过」处理（门控不开 / 不触发）。
pub(crate) fn request_privacy_probe(
    context: &ITfContext,
    client_id: u32,
    engine: SharedClient,
    shared: Rc<Shared>,
) -> Result<()> {
    let session = PrivacyProbeSession {
        context: context.clone(),
        engine,
        shared,
    };
    super::update::request(context, client_id, session.into(), TF_ES_READ)
}

/// 一次性的只读会话：量插入点矩形，补发给 Server 更新语音浮窗锚点。
#[implement(ITfEditSession)]
pub(crate) struct VoiceAnchorSession {
    /// 目标文档上下文。
    context: ITfContext,

    /// 引擎层：把光标矩形补发给 Server。
    engine: SharedClient,

    /// 组句状态（私密判定 + 语音态）。
    shared: Rc<Shared>,
}

impl ITfEditSession_Impl for VoiceAnchorSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        // 从框架的 C++ 调进来：panic 不能越过 FFI。
        let result = catch_unwind(AssertUnwindSafe(|| {
            // 触发这一刻现查私密：点进密码 / 无痕框后旧判定还是假，
            // 查出私密立刻报 Server 作废刚开的录音，锚点也不补发。
            let reading = context_probe(&self.context, ec);
            let outcome = reading.outcome;
            note_privacy_probe(&self.context, ec, reading);
            apply_probe_outcome(&self.shared, &self.engine, outcome);
            // 不再要求语音进行中：模型缺失等没开始成时 Server 浮窗显示
            // 原因提示，同样要贴光标（真机：提示跟鼠标）。迟到的补发
            // Server 只在语音中 / 提示显示中才收，不会重开录音。
            if self.shared.is_private() {
                log("voice anchor session: private, skipped");
                return;
            }
            let Some(rect) = caret_rect(&self.context, ec) else {
                log("voice anchor session: caret_rect failed, keeping fallback anchor");
                return;
            };
            log(&format!(
                "voice anchor session: caret rect=({},{},{},{})",
                rect.left, rect.top, rect.right, rect.bottom
            ));
            match self.engine.try_borrow_mut() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(client) => {
                        if let Err(error) = client.voice_anchor(rect) {
                            log(&format!("补发语音浮窗光标锚点失败: {error}"));
                        }
                    }
                    None => log("voice anchor session: not connected, anchor dropped"),
                },
                // 引擎正被按键处理借用：这一记锚点丢弃，浮窗留在退路锚点。
                Err(_) => log("voice anchor session: engine busy, anchor dropped"),
            }
        }));
        match result {
            Ok(()) => Ok(()),
            Err(_) => {
                log("语音浮窗锚点会话 panic（已兜住）");
                Err(Error::from(E_FAIL))
            }
        }
    }
}

/// 请求一个异步只读会话量光标矩形补发锚点。`Ok` 只说明已受理；
/// 量不到 / 已松开时什么都不发，浮窗留在按下时的退路锚点上。
pub(crate) fn request_voice_anchor(
    context: &ITfContext,
    client_id: u32,
    engine: SharedClient,
    shared: Rc<Shared>,
) -> Result<()> {
    // 混版拦截：老 Server 不认 anchor_only、忽略未知字段会把补发误读成
    // 普通按下，一段结束后补发迟到就重开录音。Server 没自报 >= 13
    // 就不发补发，浮窗留在退路锚点（键盘组句锚点 / 鼠标按下处）。
    if SERVER_PROTOCOL.with(|slot| slot.get()) < 13 {
        log("voice anchor: server protocol < 13, anchor supplement suppressed");
        return Ok(());
    }
    let session = VoiceAnchorSession {
        context: context.clone(),
        engine,
        shared,
    };
    super::update::request(context, client_id, session.into(), TF_ES_READ)
}
