//! 组句起始时读应用光标前的文字，给本地整句模型当前文（对应 macOS 壳的 `surrounding_text`），
//! 顺手按输入范围判这个输入框私密不私密（[`private_input`]）。在起组句的那次读写会话里做（此时选区还是原来的插入点，
//! 拼音还没插进去），不另开会话。

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VT_EMPTY, VT_UNKNOWN};
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, IS_ALPHANUMERIC_PIN, IS_NUMERIC_PASSWORD, IS_NUMERIC_PIN, IS_PASSWORD,
    IS_PRIVATE, ITfContext, ITfInputScope, ITfProperty, ITfRange, InputScope, TF_ANCHOR_START,
    TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::core::Interface;

/// 往前读多少字（与 macOS 壳的 `RESCORE_LOOKBACK` 一致）。
const LOOKBACK: i32 = 64;

/// 起组句时对输入框的判断：私密不私密，以及不私密时光标前的文字。
pub(crate) struct InputContext {
    /// 输入范围声明了私密 / 密码 / PIN（[`SECRET_SCOPES`]）：不读前文，Server 侧不学不记不发云端。
    pub(crate) private: bool,

    /// 当前选区起点之前最多 [`LOOKBACK`] 个 UTF-16 单元的文本。私密、没有选区、读不到时为 `None`。
    pub(crate) before: Option<String>,
}

/// 起组句时读一次：先判私密，不私密再读前文。
pub(crate) fn input_context(context: &ITfContext, ec: u32) -> InputContext {
    let Some(range) = selection_start(context, ec) else {
        return InputContext {
            private: false,
            before: None,
        };
    };
    if private_input(context, ec, &range) {
        return InputContext {
            private: true,
            before: None,
        };
    }
    InputContext {
        private: false,
        before: text_before_caret(context, ec, range),
    }
}

/// `range`（已折成插入点）之前最多 [`LOOKBACK`] 个 UTF-16 单元的文本；读不到 / 为空是 `None`。
fn text_before_caret(context: &ITfContext, ec: u32, range: ITfRange) -> Option<String> {
    let _ = context;
    let mut shifted = 0i32;
    unsafe { range.ShiftStart(ec, -LOOKBACK, &mut shifted, std::ptr::null()) }.ok()?;
    if shifted == 0 {
        return None;
    }
    let mut buf = [0u16; LOOKBACK as usize];
    let mut fetched = 0u32;
    unsafe { range.GetText(ec, 0, &mut buf, &mut fetched) }.ok()?;
    let text = String::from_utf16_lossy(&buf[..fetched as usize]);
    (!text.is_empty()).then_some(text)
}

/// 选区折成起点（插入点）。
fn selection_start(context: &ITfContext, ec: u32) -> Option<ITfRange> {
    let mut selection = [TF_SELECTION::default()];
    let mut fetched = 0u32;
    unsafe {
        context
            .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
            .ok()?;
    }
    if fetched == 0 {
        return None;
    }
    // GetSelection 移交 range 的所有权（ManuallyDrop），取出后由这里释放。
    let range = unsafe { ManuallyDrop::take(&mut selection[0].range) }?;
    unsafe { range.Collapse(ec, TF_ANCHOR_START) }.ok()?;
    Some(range)
}

/// 算作私密的输入范围：密码 / PIN 之外还有 `IS_PRIVATE`——Chromium（Edge / Chrome）给密码框与无痕窗口里所有输入框报的
/// 都是它（含义是「别学」），不是 `IS_PASSWORD`。真正的密码框另有 `KEYBOARD_DISABLED` compartment 让整键放行
/// （见 [`crate::com::context`]），到不了这里；这里兜的是没禁键盘但声明了私密的输入框：照常组句，但不读前文、不学、不记、不发云端。
const SECRET_SCOPES: [InputScope; 5] = [
    IS_PASSWORD,
    IS_PRIVATE,
    IS_NUMERIC_PASSWORD,
    IS_NUMERIC_PIN,
    IS_ALPHANUMERIC_PIN,
];

/// 一次输入作用域探针的结论。四分而不是「私密 / 不私密」：
/// 查不到作用域不等于确知普通，只有明确的「应用不支持这个属性」
/// 才走受控兼容（见 `mode::field_grade` 的前置条件），其余失败
/// （没选区、属性值畸形、取作用域列表失败）一律未知、不放行语音。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeProbe {
    /// 作用域里含密码 / PIN / 私密类：私密字段。
    Private,

    /// 作用域列表非空且不含私密类：确知普通字段。
    Ordinary,

    /// 应用明确不支持输入作用域属性（`E_NOTIMPL`，或属性值
    /// `VT_EMPTY` 表示该范围没有声明）：记事本一类。不是确知
    /// 普通，调用方只能在键盘未禁、前台、上下文与选区都在等
    /// 受控条件下按普通兼容，真密码框另有禁键盘 compartment 拦。
    Unsupported,

    /// 没选区或查询以其他方式失败：无法确认，不放行。
    Unknown,
}

/// 一次探针的完整读数：结论 + 输入作用域属性覆盖的跨度。
/// 跨度是同一 `ITfContext` 内区分字段的身份依据：普通框与
/// 密码框（或另一个普通框）的作用域属性跨度不同，探针据此
/// 递增字段身份，旧字段的录音 / 迟到文本随代次变化作废。
/// 拿不到跨度为 `None`，身份退回只认上下文（残留窗口见
/// `voice_anchor` 的探针记录注释）。
pub(crate) struct ProbeReading {
    pub(crate) outcome: ScopeProbe,

    pub(crate) span: Option<ITfRange>,
}

/// 只读会话里现查这个上下文的字段等级（语音触发前 / 录音中 /
/// 门控上报前刷新，不信起组句时记下的旧值：同一文档里从普通框
/// 点进密码 / 无痕框，旧值还是假）。
pub(crate) fn context_probe(context: &ITfContext, ec: u32) -> ProbeReading {
    let Some(range) = selection_start(context, ec) else {
        // 没选区就没有可确认的字段：未知，不拿「查过」冒充普通。
        return ProbeReading {
            outcome: ScopeProbe::Unknown,
            span: None,
        };
    };
    scope_reading(context, ec, &range)
}

/// 输入框声明了私密类输入范围。起组句判私密只认确知私密；
/// 不支持 / 未知按不私密照常组句（语音门控另按四分结论判，
/// 不在这里放行）。
fn private_input(context: &ITfContext, ec: u32, range: &ITfRange) -> bool {
    scope_reading(context, ec, range).outcome == ScopeProbe::Private
}

/// 读 `range` 处的输入作用域属性并分类；属性在时顺带取它覆盖
/// 的跨度作字段身份（值为空的跨度同样能区分字段）。
fn scope_reading(context: &ITfContext, ec: u32, range: &ITfRange) -> ProbeReading {
    let property = match unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE) } {
        Ok(property) => property,
        Err(error) => {
            return ProbeReading {
                outcome: if error.code() == E_NOTIMPL {
                    ScopeProbe::Unsupported
                } else {
                    ScopeProbe::Unknown
                },
                span: None,
            };
        }
    };
    let mut span: Option<ITfRange> = None;
    // FindRange 在 ITfProperty 上，GetAppProperty 只给只读接口：
    // 对同一属性对象试 cast，cast 或 FindRange 失败只丢身份
    // 跨度（身份退回只认上下文），不改结论分类。
    if let Ok(full) = property.cast::<ITfProperty>() {
        let _ = unsafe { full.FindRange(ec, range, &mut span, TF_ANCHOR_START) };
    }
    let value = match unsafe { property.GetValue(ec, range) } {
        Ok(value) => value,
        Err(error) => {
            return ProbeReading {
                outcome: if error.code() == E_NOTIMPL {
                    ScopeProbe::Unsupported
                } else {
                    ScopeProbe::Unknown
                },
                span,
            };
        }
    };
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal 那个联合体成员。
    let scope: ITfInputScope = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt == VT_EMPTY {
            // 该范围没有声明输入作用域：应用不支持这个属性的
            // 明确信号，走受控兼容而不是未知。
            return ProbeReading {
                outcome: ScopeProbe::Unsupported,
                span,
            };
        }
        if inner.vt != VT_UNKNOWN {
            return ProbeReading {
                outcome: ScopeProbe::Unknown,
                span,
            };
        }
        match inner.Anonymous.punkVal.as_ref() {
            Some(punk) => match punk.cast() {
                Ok(scope) => scope,
                Err(_) => {
                    return ProbeReading {
                        outcome: ScopeProbe::Unknown,
                        span,
                    };
                }
            },
            None => {
                return ProbeReading {
                    outcome: ScopeProbe::Unknown,
                    span,
                };
            }
        }
    };
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0u32;
    if unsafe { scope.GetInputScopes(&mut scopes, &mut count) }.is_err() || scopes.is_null() {
        return ProbeReading {
            outcome: ScopeProbe::Unknown,
            span,
        };
    }
    // SAFETY: GetInputScopes 返回 count 个元素的 CoTaskMem 数组，由调用方释放。
    let list = unsafe {
        let list = std::slice::from_raw_parts(scopes, count as usize).to_vec();
        CoTaskMemFree(Some(scopes.cast()));
        list
    };
    let outcome = if list.is_empty() {
        // 空列表没有声明任何作用域，不能当确知普通。
        ScopeProbe::Unknown
    } else if list.iter().any(|scope| SECRET_SCOPES.contains(scope)) {
        ScopeProbe::Private
    } else {
        ScopeProbe::Ordinary
    };
    ProbeReading { outcome, span }
}
