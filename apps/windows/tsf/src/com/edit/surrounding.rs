//! 组句起始时读应用光标前的文字，给本地整句模型当前文（对应 macOS 壳的 `surrounding_text`），
//! 顺手按输入范围判这个输入框私密不私密（[`context_private`] 三范围聚合）。在起组句的那次读写会话里做（此时选区还是原来的插入点，
//! 拼音还没插进去），不另开会话。

use std::mem::ManuallyDrop;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VT_EMPTY, VT_UNKNOWN};
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, ITfContext, ITfInputScope, ITfRange, ITfReadOnlyProperty, InputScope,
    TF_ANCHOR_END, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::core::Interface;

use crate::com::field::{
    ProbeUnknown, RangeEvidence, ScopeEvidence, aggregate_range_evidence,
    classify_property_acquire, classify_scopes,
};

/// 往前读多少字（与 macOS 壳的 `RESCORE_LOOKBACK` 一致）。
const LOOKBACK: i32 = 64;

/// 起组句时对输入框的判断：私密不私密，以及确知普通时光标前的文字。
pub(crate) struct InputContext {
    /// 不是确知普通字段（私密，或查不到作用域的未知）：
    /// 不读前文，Server 侧不学不记不发云端。键盘组句 / 上屏
    /// 不受影响——未知只限学习、记录与前文（B01/B03/B20
    /// 私密隔离），普通键盘可用性不降（B12）。旧逻辑只查
    /// 折叠起点一个范围、查不到按不私密，未知字段仍会学、
    /// 记、读前文，是 fail-open。
    pub(crate) private: bool,

    /// 当前选区起点之前最多 [`LOOKBACK`] 个 UTF-16 单元的文本。
    /// 非确知普通、没有选区、读不到时为 `None`。
    pub(crate) before: Option<String>,
}

/// 起组句时读一次：先按三范围聚合判确知普通与否
/// （与语音门控同一口径 [`context_private`]），确知普通
/// 才读前文。
pub(crate) fn input_context(context: &ITfContext, ec: u32) -> InputContext {
    let Some(range) = selection_start(context, ec) else {
        return InputContext {
            private: true,
            before: None,
        };
    };
    if context_private(context, ec).0 != Some(false) {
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
    // 合并口径 fail-closed（`aggregate_range_evidence`）：
    // 任一私密即私密；普通必须有已知非私密作用域、且其余
    // 范围全是缺失（没声明）；未知值与执行异常一律未知，
    // 不被前一范围的缺失 / 空列表遮蔽。
    // 只查折叠起点一处会把本可确知的普通框误判 Unknown
    // （B18），只查选区又可能漏掉边界另一侧的私密声明。
    let mut ranges = Vec::new();
    let mut range_failures = 0usize;
    for anchor in [TF_ANCHOR_START, TF_ANCHOR_END] {
        match unsafe { selection.Clone() } {
            Ok(collapsed) if unsafe { collapsed.Collapse(ec, anchor) }.is_ok() => {
                ranges.push(collapsed);
            }
            // 克隆 / 折叠失败的范围没查成：记执行异常参与
            // 聚合，不静默省略（省略等于当它没声明，可能
            // 正好漏掉边界另一侧的私密声明）。
            _ => range_failures += 1,
        }
    }
    ranges.push(selection);
    // 指纹按作用域值并集算：同一字段在几个范围上重复声明
    // 同一作用域，指纹不变，不误触发代次递增作废录音。
    // 三个范围全查完再聚合（不早退）：私密优先、未知值与
    // 执行异常不被前一范围的缺失遮蔽，聚合口径见
    // `aggregate_range_evidence` 纯函数（任意顺序一致）。
    let mut union: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut evidence: Vec<RangeEvidence> = Vec::with_capacity(ranges.len());
    for range in &ranges {
        // 每个范围两个属性来源各一份证据一起聚合（见
        // `input_scopes`）：来源冲突私密胜，任一来源执行
        // 异常不被另一来源的普通盖掉。
        for (range_evidence, values) in input_scopes(context, ec, range) {
            union.extend(values.iter().copied());
            evidence.push(range_evidence);
        }
    }
    for _ in 0..range_failures {
        evidence.push(RangeEvidence::Failed(ProbeUnknown::RangeUnavailable));
    }
    let (result, reason) = aggregate_range_evidence(&evidence);
    match result {
        Some(_) => (result, scope_fingerprint(union.iter().copied()), None),
        None => (None, 0, reason),
    }
}

/// 输入作用域列表指纹：顺序敏感的 FNV-1a，空列表也给非零值
/// （「查过、作用域为空」与「查不到」在身份上要分开）。
fn scope_fingerprint(scopes: impl IntoIterator<Item = i32>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for scope in scopes {
        hash ^= u64::from(scope as u32);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.max(1)
}

/// 一个范围的两个属性来源证据：应用属性 `GetAppProperty`
/// （Chromium 等走这条）与普通属性 `GetProperty`（部分宿主
/// 把作用域报在这边）**都查**，各一份证据一起聚合。
/// 旧逻辑先查应用属性、查到就返回、失败就 fallback：前一
/// 来源执行失败（获取 / 读值出错）后另一来源查到普通就
/// 放行，失败来源可能正是私密声明所在；先查到的普通 /
/// 空列表也会遮蔽另一来源的私密声明（来源冲突）。
/// 现在只有明确缺失（来源明确不支持、值 `VT_EMPTY`、空
/// 列表）可被另一来源的普通证据补上，获取 / 读值异常与
/// 来源冲突一律 fail-closed（聚合口径见
/// `aggregate_range_evidence`）。返回值第二项是该来源的
/// 作用域值（供指纹并集），无值为空。
fn input_scopes(context: &ITfContext, ec: u32, range: &ITfRange) -> Vec<(RangeEvidence, Vec<i32>)> {
    let app = match unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE) } {
        Ok(property) => scopes_from_property(&property, ec, range),
        Err(error) => Err(classify_property_acquire(error.code().0)),
    };
    let plain = match unsafe { context.GetProperty(&GUID_PROP_INPUTSCOPE) } {
        Ok(property) => match property.cast::<ITfReadOnlyProperty>() {
            Ok(property) => scopes_from_property(&property, ec, range),
            // ITfProperty 本应实现只读接口，转不过去是值形状
            // 异常，不是没声明。
            Err(_) => Err(ProbeUnknown::ValueNotInputScope),
        },
        Err(error) => Err(classify_property_acquire(error.code().0)),
    };
    vec![source_evidence(app), source_evidence(plain)]
}

/// 单个属性来源结果转证据：作用域列表按分类（私密 / 普通 /
/// 空列表缺失 / 未知值），错误按缺失与执行异常分开。
fn source_evidence(result: Result<Vec<InputScope>, ProbeUnknown>) -> (RangeEvidence, Vec<i32>) {
    match result {
        Ok(scopes) => {
            let values: Vec<i32> = scopes.iter().map(|scope| scope.0).collect();
            let evidence = match classify_scopes(&values) {
                ScopeEvidence::Secret => RangeEvidence::Secret,
                ScopeEvidence::Ordinary => RangeEvidence::Ordinary,
                ScopeEvidence::Unknown if values.is_empty() => {
                    RangeEvidence::Missing(ProbeUnknown::EmptyScopeList)
                }
                ScopeEvidence::Unknown => RangeEvidence::UnknownValue,
            };
            (evidence, values)
        }
        Err(reason) if reason.is_missing() => (RangeEvidence::Missing(reason), Vec::new()),
        Err(reason) => (RangeEvidence::Failed(reason), Vec::new()),
    }
}

fn scopes_from_property(
    property: &ITfReadOnlyProperty,
    ec: u32,
    range: &ITfRange,
) -> Result<Vec<InputScope>, ProbeUnknown> {
    let value =
        unsafe { property.GetValue(ec, range) }.map_err(|_| ProbeUnknown::PropertyReadFailed)?;
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal 那个联合体成员。
    let scope: ITfInputScope = unsafe {
        let inner = &value.Anonymous.Anonymous;
        // VT_EMPTY 是该范围没声明作用域（缺失）；其它非
        // VT_UNKNOWN 类型是值形状不对（执行异常），两者分开，
        // 不能把所有拿不到都当缺失被普通证据盖掉。
        if inner.vt == VT_EMPTY {
            return Err(ProbeUnknown::NoScopeDeclared);
        }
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
    if count == 0 {
        // 明确空列表：宿主没声明任何作用域，属缺失（指针
        // 可为 null）；有个数却没数组才是执行异常。
        if !scopes.is_null() {
            unsafe { CoTaskMemFree(Some(scopes.cast())) };
        }
        return Ok(Vec::new());
    }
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
