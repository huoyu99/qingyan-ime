//! 组句起始时读应用光标前的文字，给本地整句模型当前文（对应 macOS 壳的 `surrounding_text`），
//! 顺手按输入范围判这个输入框私密不私密（[`private_input`]）。在起组句的那次读写会话里做（此时选区还是原来的插入点，
//! 拼音还没插进去），不另开会话。

use std::mem::ManuallyDrop;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VT_UNKNOWN;
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, ITfContext, ITfInputScope, ITfRange, ITfReadOnlyProperty, InputScope,
    TF_ANCHOR_END, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::core::Interface;

use crate::com::field::{ProbeUnknown, ScopeEvidence, classify_scopes};

/// 往前读多少字（与 macOS 壳的 `RESCORE_LOOKBACK` 一致）。
const LOOKBACK: i32 = 64;

/// 起组句时对输入框的判断：私密不私密，以及不私密时光标前的文字。
pub(crate) struct InputContext {
    /// 输入范围声明了私密 / 密码 / PIN：不读前文，Server 侧不学不记不发云端。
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

/// 当前选区范围（不折叠）。
fn selection_range(context: &ITfContext, ec: u32) -> Option<ITfRange> {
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
    unsafe { ManuallyDrop::take(&mut selection[0].range) }
}

/// 选区折成起点（插入点）。
fn selection_start(context: &ITfContext, ec: u32) -> Option<ITfRange> {
    let range = selection_range(context, ec)?;
    unsafe { range.Collapse(ec, TF_ANCHOR_START) }.ok()?;
    Some(range)
}

/// 只读会话里现查这个上下文私密不私密（语音触发前 / 录音中 / 门控上报前刷新，
/// 不信起组句时记下的旧值：同一文档里从普通框点进密码 / 无痕框，旧值还是假）。
/// 返回 `(私密判定, 作用域指纹, 查不到的原因)`：判定 `None` 是查不到
/// （没选区 / 应用不支持输入范围属性，如记事本），调用方必须按未知
/// 处理、不放行，绝不能当「没查出私密 = 普通」；原因只进日志，
/// 真机恒 `Unknown` 时靠它分清是选区、属性还是作用域列表断的
/// （Chromium 普通框本应报 `IS_DEFAULT`、密码 / 无痕报 `IS_PRIVATE`，
/// 查不到说明探针没查到当前字段，不是作用域本身没有答案）。
/// 指纹是作用域列表的哈希（查不到为 0），进字段身份：同一
/// `ITfContext` 被不同字段复用时，作用域变了身份就变。
pub(crate) fn context_private(
    context: &ITfContext,
    ec: u32,
) -> (Option<bool>, u64, Option<ProbeUnknown>) {
    let Some(selection) = selection_range(context, ec) else {
        return (None, 0, Some(ProbeUnknown::NoSelection));
    };
    // 同一字段在不同宿主的证据形状不同：有的只在选区范围上
    // 声明作用域、折成插入点就 VT_EMPTY，有的反过来；光标
    // 停在字段边界时起点 / 终点还可能分属两边。三个范围都查，
    // 合并口径 fail-closed：任一私密即私密；普通必须有已知
    // 非私密作用域且没有任何未知值列表；其余一律未知。
    // 只查折叠起点一处会把本可确知的普通框误判 Unknown
    // （B18），只查选区又可能漏掉边界另一侧的私密声明。
    let mut ranges = vec![selection.clone()];
    for anchor in [TF_ANCHOR_START, TF_ANCHOR_END] {
        if let Ok(collapsed) = unsafe { selection.Clone() }
            && unsafe { collapsed.Collapse(ec, anchor) }.is_ok()
        {
            ranges.push(collapsed);
        }
    }
    // 指纹按作用域值并集算：同一字段在几个范围上重复声明
    // 同一作用域，指纹不变，不误触发代次递增作废录音。
    let mut union: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut saw_ordinary = false;
    let mut first_unknown: Option<ProbeUnknown> = None;
    for range in &ranges {
        match input_scopes(context, ec, range) {
            Ok(scopes) => {
                let values: Vec<i32> = scopes.iter().map(|scope| scope.0).collect();
                union.extend(values.iter().copied());
                match classify_scopes(&values) {
                    ScopeEvidence::Secret => {
                        return (
                            Some(true),
                            scope_fingerprint(&union.iter().copied().collect::<Vec<_>>()),
                            None,
                        );
                    }
                    ScopeEvidence::Ordinary => saw_ordinary = true,
                    ScopeEvidence::Unknown => {
                        first_unknown.get_or_insert(if values.is_empty() {
                            ProbeUnknown::EmptyScopeList
                        } else {
                            ProbeUnknown::UnknownScopeValue
                        });
                    }
                }
            }
            Err(reason) => {
                first_unknown.get_or_insert(reason);
            }
        }
    }
    if saw_ordinary && first_unknown.is_none() {
        (
            Some(false),
            scope_fingerprint(&union.iter().copied().collect::<Vec<_>>()),
            None,
        )
    } else if saw_ordinary
        && matches!(
            first_unknown,
            Some(
                ProbeUnknown::ValueNotInputScope
                    | ProbeUnknown::PropertyUnavailable
                    | ProbeUnknown::ScopeListUnavailable
                    | ProbeUnknown::EmptyScopeList
            )
        )
    {
        // 至少一处范围给出了已知非私密作用域，其余范围只是
        // 没声明（VT_EMPTY / 空列表）：普通证据成立。
        // 含未知值的列表不在此列——未知值可能是未来私密类。
        (
            Some(false),
            scope_fingerprint(&union.iter().copied().collect::<Vec<_>>()),
            None,
        )
    } else {
        (None, 0, first_unknown)
    }
}

/// 输入作用域列表指纹：顺序敏感的 FNV-1a，空列表也给非零值
/// （「查过、作用域为空」与「查不到」在身份上要分开）。
fn scope_fingerprint(scopes: &[i32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for scope in scopes {
        hash ^= u64::from(*scope as u32);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.max(1)
}

/// 输入框声明了私密类输入范围（密码 / PIN / `IS_PRIVATE`，
/// 分类口径见 [`classify_scopes`]）。拿不到属性按不私密：
/// 这条只决定读不读前文给本地模型，语音门控走
/// [`context_private`] 的 fail-closed 口径，两者不混。
fn private_input(context: &ITfContext, ec: u32, range: &ITfRange) -> bool {
    match input_scopes(context, ec, range) {
        Ok(scopes) => {
            let values: Vec<i32> = scopes.iter().map(|scope| scope.0).collect();
            classify_scopes(&values) == ScopeEvidence::Secret
        }
        // 不支持输入范围属性的应用（如记事本）GetValue 会失败，按不私密
        Err(_) => false,
    }
}

/// 应用给 `range` 声明的全部输入范围；哪一步拿不到就报哪一步的原因。
/// 先查应用属性 `GetAppProperty`（Chromium 等走这条），拿不到
/// 再查普通属性 `GetProperty`（部分宿主把作用域报在这边）；
/// 两边都拿不到才报未知，不以任一边的失败掩盖另一边的证据。
fn input_scopes(
    context: &ITfContext,
    ec: u32,
    range: &ITfRange,
) -> Result<Vec<InputScope>, ProbeUnknown> {
    let mut first_error = ProbeUnknown::PropertyUnavailable;
    if let Ok(property) = unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE) } {
        match scopes_from_property(&property, ec, range) {
            Ok(scopes) => return Ok(scopes),
            Err(reason) => first_error = reason,
        }
    }
    let property = unsafe { context.GetProperty(&GUID_PROP_INPUTSCOPE) }
        .map_err(|_| first_error)?
        .cast::<ITfReadOnlyProperty>()
        .map_err(|_| first_error)?;
    scopes_from_property(&property, ec, range)
}

fn scopes_from_property(
    property: &ITfReadOnlyProperty,
    ec: u32,
    range: &ITfRange,
) -> Result<Vec<InputScope>, ProbeUnknown> {
    let value =
        unsafe { property.GetValue(ec, range) }.map_err(|_| ProbeUnknown::PropertyUnavailable)?;
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal 那个联合体成员。
    let scope: ITfInputScope = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt != VT_UNKNOWN {
            return Err(ProbeUnknown::ValueNotInputScope);
        }
        inner
            .Anonymous
            .punkVal
            .as_ref()
            .ok_or(ProbeUnknown::ValueNotInputScope)?
            .cast()
            .map_err(|_| ProbeUnknown::ValueNotInputScope)?
    };
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe { scope.GetInputScopes(&mut scopes, &mut count) }
        .map_err(|_| ProbeUnknown::ScopeListUnavailable)?;
    if scopes.is_null() {
        return Err(ProbeUnknown::ScopeListUnavailable);
    }
    // SAFETY: GetInputScopes 返回 count 个元素的 CoTaskMem 数组，由调用方释放。
    unsafe {
        let list = std::slice::from_raw_parts(scopes, count as usize).to_vec();
        CoTaskMemFree(Some(scopes.cast()));
        Ok(list)
    }
}
