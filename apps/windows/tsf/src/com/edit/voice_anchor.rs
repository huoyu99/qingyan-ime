//! 语音提示浮窗贴光标：触发时先按旧路报 Server 开录音（键盘退到组句锚点 /
//! 鼠标处、右键退到按下处，保证录音即时），再请求一个异步只读编辑会话量
//! 插入点矩形，量到后补发一记 `anchor_only` 的光标矩形，Server 只更新浮窗
//! 锚点。键盘触发在击键 sink 里请求；右键长按触发在 Server，下发的
//! `voice_active` 跳变到 DLL 时在 `apply_input_settings` 里请求，统一贴光标。
//!
//! 补发带 `anchor_only`：这一段已经结束时 Server 直接丢弃，不会重开录音；
//! 会话里再查一次语音态，已结束就不发，省一记无用消息。

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::UI::TextServices::{
    ITfContext, ITfEditSession, ITfEditSession_Impl, TF_ES_READ,
};
use windows::core::{Error, Result, implement};

use super::anchor::caret_rect;
use super::surrounding::context_private;
use crate::com::composition::Shared;
use crate::com::log::log;
use crate::com::service::SharedClient;

/// 私密探针缓存条目：(上下文裸指针, 查完时刻, 结果, 作用域指纹)。
type PrivacyProbeEntry = (isize, Instant, Option<bool>, u64);

thread_local! {
    /// 最近一次私密探针结果。结果 `None` 是查不到输入范围（记事本等），
    /// 与「查过、不私密」分开记，门控只认新鲜且确知非私密的探针，
    /// 查不到按未知不放行。指纹进字段身份，同一上下文换字段时
    /// 作用域变了身份就变。
    static PRIVACY_PROBE: Cell<Option<PrivacyProbeEntry>> = const { Cell::new(None) };

    /// Server 自报的协议版本（`InputSettings.server_protocol`，每拍 SyncMode
    /// 更新）；老 Server 不带读成 0。锚点补发只在 >= 13 时发，见
    /// [`request_voice_anchor`]。
    static SERVER_PROTOCOL: Cell<u32> = const { Cell::new(0) };

    /// 探针在途去重的单调时钟起点（只算差值，不读墙钟）。
    static PROBE_CLOCK: Cell<Option<Instant>> = const { Cell::new(None) };

    /// 最近一次探针的脱敏诊断（上下文裸指针, 时刻, 结果, 原因,
    /// 指纹）：热键命中时记进日志，分清 synthetic 键没到 TSF、
    /// 设置没下发、还是字段判 Unknown（及哪一步断的）。
    static PROBE_DIAGNOSTIC: Cell<Option<(isize, Instant, Option<bool>, Option<&'static str>, u64)>> =
        const { Cell::new(None) };
}

fn probe_now_ms() -> u64 {
    PROBE_CLOCK.with(|slot| {
        let start = slot.get().unwrap_or_else(|| {
            let now = Instant::now();
            slot.set(Some(now));
            now
        });
        u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
    })
}

/// 记下 Server 自报的协议版本（`apply_input_settings` 每拍调）。
pub(crate) fn note_server_protocol(version: u32) {
    SERVER_PROTOCOL.with(|slot| slot.set(version));
}

/// 这个上下文的私密探针在 `max_age` 内查过：外层 `Some` 是查过，
/// 内层是（结果, 查完至今时长, 作用域指纹），结果 `None` 是查不到
/// 输入范围（未知，不放行）。没查过 / 太旧 / 换了上下文为 `None`。
/// 时长给调用方提前刷新用：只在过期后才重查会让上报在真假间按拍
/// 抖动（过期那拍报假、探针回来下一拍报真、再过期再报假），
/// 必须过期前就续查。
pub(crate) fn privacy_probe_fresh(
    context: &ITfContext,
    max_age: Duration,
) -> Option<(Option<bool>, Duration, u64)> {
    use windows::core::Interface;
    PRIVACY_PROBE.with(|slot| match slot.get() {
        Some((raw, at, result, fingerprint))
            if raw == context.as_raw() as isize && at.elapsed() <= max_age =>
        {
            Some((result, at.elapsed(), fingerprint))
        }
        _ => None,
    })
}

fn note_privacy_probe(context: &ITfContext, result: Option<bool>, fingerprint: u64) {
    note_privacy_probe_with_reason(context, result, fingerprint, None);
}

fn note_privacy_probe_with_reason(
    context: &ITfContext,
    result: Option<bool>,
    fingerprint: u64,
    reason: Option<&'static str>,
) {
    use windows::core::Interface;
    PRIVACY_PROBE.with(|slot| {
        slot.set(Some((
            context.as_raw() as isize,
            Instant::now(),
            result,
            fingerprint,
        )))
    });
    PROBE_DIAGNOSTIC.with(|slot| {
        slot.set(Some((
            context.as_raw() as isize,
            Instant::now(),
            result,
            reason,
            fingerprint,
        )))
    });
}

/// 这个上下文最近一次探针的脱敏诊断串（热键判定日志用）：
/// 结果分 ordinary/private/unknown，原因只记分类标签，
/// 指纹只记有无，不记作用域原文与任何用户内容。
pub(crate) fn privacy_probe_diagnostic(context: &ITfContext) -> String {
    use windows::core::Interface;
    PROBE_DIAGNOSTIC.with(|slot| match slot.get() {
        Some((raw, at, result, reason, fingerprint))
            if raw == context.as_raw() as isize =>
        {
            let result = match result {
                Some(false) => "ordinary-scope",
                Some(true) => "private-scope",
                None => "unknown",
            };
            format!(
                "probe_result={result} probe_reason={} probe_age_ms={} scope_fingerprint_present={}",
                reason.unwrap_or("none"),
                at.elapsed().as_millis(),
                fingerprint != 0
            )
        }
        _ => "probe_result=none probe_reason=no-probe-for-context".to_owned(),
    })
}

/// 字段失效时清探针缓存：在途探针由序号门作废，缓存里的旧结果
/// 也不许再给新字段当「新鲜探针」用。
pub(crate) fn clear_privacy_probe() {
    PRIVACY_PROBE.with(|slot| slot.set(None));
    PROBE_DIAGNOSTIC.with(|slot| slot.set(None));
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

/// 一次性的只读会话：现查输入作用域私密不私密（`IS_PASSWORD` / `IS_PRIVATE`
/// 等），刷新共享状态并报 Server。门控上报、触发前、录音中 Poll 都靠它
/// 把陈旧私密判定刷掉；查不到作用域只记探针时刻，不改现有判定。
#[implement(ITfEditSession)]
pub(crate) struct PrivacyProbeSession {
    context: ITfContext,
    engine: SharedClient,
    shared: Rc<Shared>,
    /// 探针序号与请求时纪元：迟到 / 被取代 / 已失效的结果不许落。
    sequence: u64,
    epoch: u64,
}

impl ITfEditSession_Impl for PrivacyProbeSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        let result = catch_unwind(AssertUnwindSafe(|| {
            // 迟到探针拒绝：请求后字段已失效、或已有更新的探针发出，
            // 这记结果描述的可能已不是当前字段，整份丢弃——不改共享
            // 私密判定、不报 Privacy、不刷新探针缓存。
            if !crate::com::field::probe_accept(self.sequence, self.epoch) {
                log("privacy probe: late probe dropped");
                return;
            }
            let (private, fingerprint, unknown) = context_private(&self.context, ec);
            match unknown {
                Some(reason) => log(&format!(
                    "privacy probe: result=None reason={}",
                    reason.label()
                )),
                None => log(&format!("privacy probe: result={private:?}")),
            }
            note_privacy_probe_with_reason(
                &self.context,
                private,
                fingerprint,
                unknown.map(|reason| reason.label()),
            );
            if let Some(private) = private {
                apply_privacy(&self.shared, &self.engine, private);
            }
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

/// 请求一个异步只读会话现查私密。`Ok` 只说明已受理（或同上下文
/// 已有在途探针、等它落地即可），结果落到探针记录与共享状态；
/// 受理失败调用方按「没查过」处理（门控不开 / 不触发），且清
/// 在途标记让下一拍重试。同上下文在途去重见 `com::field::ProbeGate`：
/// 轮询每 80 ms 续查不能把在途探针反复打成迟到。
pub(crate) fn request_privacy_probe(
    context: &ITfContext,
    client_id: u32,
    engine: SharedClient,
    shared: Rc<Shared>,
) -> Result<()> {
    use windows::core::Interface;
    let Some((sequence, epoch)) =
        crate::com::field::probe_request(context.as_raw() as isize, probe_now_ms())
    else {
        return Ok(());
    };
    let session = PrivacyProbeSession {
        context: context.clone(),
        engine,
        shared,
        sequence,
        epoch,
    };
    let requested = super::update::request(context, client_id, session.into(), TF_ES_READ);
    if requested.is_err() {
        crate::com::field::probe_abandon(sequence);
    }
    requested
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

    /// 请求时字段纪元：执行时纪元变了说明字段已换，
    /// 私密复查与锚点补发整份丢弃，不落进新字段。
    epoch: u64,
}

impl ITfEditSession_Impl for VoiceAnchorSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        // 从框架的 C++ 调进来：panic 不能越过 FFI。
        let result = catch_unwind(AssertUnwindSafe(|| {
            // 触发这一刻现查私密：点进密码 / 无痕框后旧判定还是假，
            // 查出私密立刻报 Server 作废刚开的录音，锚点也不补发。
            // 请求后字段已失效（切字段 / 失焦）：这记会话描述的是
            // 旧字段，私密复查与锚点补发整份丢弃。
            if !crate::com::field::epoch_current(self.epoch) {
                log("voice anchor session: field changed, dropped");
                return;
            }
            let (private, fingerprint, unknown) = context_private(&self.context, ec);
            if let Some(reason) = unknown {
                log(&format!(
                    "voice anchor session: privacy unknown reason={}",
                    reason.label()
                ));
            }
            note_privacy_probe_with_reason(
                &self.context,
                private,
                fingerprint,
                unknown.map(|reason| reason.label()),
            );
            if let Some(private) = private {
                apply_privacy(&self.shared, &self.engine, private);
            }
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
        epoch: crate::com::field::current_epoch(),
    };
    super::update::request(context, client_id, session.into(), TF_ES_READ)
}
