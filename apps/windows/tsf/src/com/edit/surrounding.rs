//! 组句起始时读应用光标前的文字，给本地整句模型当前文（对应 macOS 壳的 `surrounding_text`），
//! 顺手按输入范围判这个输入框私密不私密（[`context_private`] 三范围聚合）。在起组句的那次读写会话里做（此时选区还是原来的插入点，
//! 拼音还没插进去），不另开会话。

use std::mem::ManuallyDrop;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VT_EMPTY, VT_UNKNOWN, VariantClear};
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, IEnumTfProperties, IEnumTfPropertyValue, ITfContext, ITfInputScope,
    ITfProperty, ITfRange, ITfReadOnlyProperty, InputScope, TF_ANCHOR_END, TF_ANCHOR_START,
    TF_DEFAULT_SELECTION, TF_PROPERTYVAL, TF_SELECTION,
};
use windows::core::Interface;

use crate::com::field::{
    EnumNext, MAX_INPUT_SCOPES, ProbeUnknown, RangeEvidence, ScopeEvidence, ScopeListShape,
    aggregate_range_evidence, classify_enum_next, classify_property_acquire_raw,
    classify_scope_list, classify_scopes, enumeration_evidence,
};
use crate::com::log::log;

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
    // 范围带标签进诊断：矩阵要分清证据来自折叠起点 /
    // 终点还是选区本身（同字段非空选择范围是 B18 下一
    // 步要验的正证据路径），只记标签与空 / 非空形状，
    // 不记文本。
    let mut ranges: Vec<(&str, ITfRange)> = Vec::new();
    let mut range_failures = 0usize;
    for (label, anchor) in [("start", TF_ANCHOR_START), ("end", TF_ANCHOR_END)] {
        match unsafe { selection.Clone() } {
            Ok(collapsed) if unsafe { collapsed.Collapse(ec, anchor) }.is_ok() => {
                ranges.push((label, collapsed));
            }
            // 克隆 / 折叠失败的范围没查成：记执行异常参与
            // 聚合，不静默省略（省略等于当它没声明，可能
            // 正好漏掉边界另一侧的私密声明）。
            _ => range_failures += 1,
        }
    }
    ranges.push(("selection", selection));
    // 指纹按作用域值并集算：同一字段在几个范围上重复声明
    // 同一作用域，指纹不变，不误触发代次递增作废录音。
    // 三个范围全查完再聚合（不早退）：私密优先、未知值与
    // 执行异常不被前一范围的缺失遮蔽，聚合口径见
    // `aggregate_range_evidence` 纯函数（任意顺序一致）。
    let mut union: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
    let mut evidence: Vec<RangeEvidence> = Vec::with_capacity(ranges.len());
    let mut diagnostics: Vec<String> = Vec::new();
    // 普通属性枚举快照只在普通属性获取失败时才建（见
    // `input_scopes`），三个范围共用同一份枚举结果、
    // 各自按当前范围扫值，不重复枚举。
    let mut enumerated: Option<EnumeratedProperties> = None;
    for (label, range) in &ranges {
        // 每个范围两个属性来源各一份证据一起聚合（见
        // `input_scopes`）：来源冲突私密胜，任一来源执行
        // 异常不被另一来源的普通盖掉。
        for ((range_evidence, values), diagnostic) in
            input_scopes(context, ec, label, range, &mut enumerated)
        {
            union.extend(values.iter().copied());
            evidence.push(range_evidence);
            // 三个范围同形状的诊断只留一份，日志里看得出
            // 两来源各自原始 HRESULT / out 指针 / GetValue
            // 结果即可，不刷屏。
            if !diagnostics.contains(&diagnostic) {
                diagnostics.push(diagnostic);
            }
        }
    }
    for _ in 0..range_failures {
        evidence.push(RangeEvidence::Failed(ProbeUnknown::RangeUnavailable));
    }
    let (result, reason) = aggregate_range_evidence(&evidence);
    // 诊断带上本次判定结果一起记，且不去重：探针轮询
    // 在 debug 下逐次留痕，smoke 按阶段快照导出时普通 /
    // 密码 / 失焦各阶段的原始来源都在，不被上一阶段同
    // 形状的诊断去重吞掉（B18 普通阶段证据曾因此丢失）。
    // 只含 HRESULT / 指针空非空 / vt / 作用域枚举值 /
    // 判定结果，不含字段文本；日志开关默认关。
    log(&format!(
        "privacy probe sources: {} result={result:?} reason={}",
        diagnostics.join(" | "),
        reason.map_or("-", ProbeUnknown::label)
    ));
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
/// `aggregate_range_evidence`）。
///
/// 两来源都走原始 vtable 调用看 HRESULT + out 指针，
/// 不用高层包装的 `Result`：`GetAppProperty` 文档化的
/// `S_FALSE`（属主不支持该属性）+ 空指针会被包装折成
/// 合成错误，明确不支持误记获取异常、盖掉另一来源的
/// 普通证据（B18）。分类口径见
/// `classify_property_acquire_raw`。返回值第二项是该
/// 来源作用域值（供指纹并集），第三项是脱敏诊断串。
fn input_scopes(
    context: &ITfContext,
    ec: u32,
    label: &str,
    range: &ITfRange,
    enumerated: &mut Option<EnumeratedProperties>,
) -> Vec<((RangeEvidence, Vec<i32>), String)> {
    let (app, app_diag) = match acquire_app_property(context) {
        (Ok(property), diag) => {
            let (result, read_diag) = scopes_from_property(&property, ec, range);
            (result, format!("{diag} {read_diag}"))
        }
        (Err(reason), diag) => (Err(reason), diag),
    };
    let track_diag = track_properties_diag(context, ec, range);
    let mut sources = vec![(
        source_evidence(app),
        format!(
            "range={label} shape[{}] app[{app_diag}] track[{track_diag}]",
            range_shape_diag(ec, range)
        ),
    )];
    match acquire_plain_property(context) {
        (Ok(property), diag) => {
            let (plain, plain_diag) = match property.cast::<ITfReadOnlyProperty>() {
                Ok(property) => {
                    let (result, read_diag) = scopes_from_property(&property, ec, range);
                    (result, format!("{diag} {read_diag}"))
                }
                // ITfProperty 本应实现只读接口，转不过去是值形状
                // 异常，不是没声明。
                Err(_) => (Err(ProbeUnknown::ValueNotInputScope), diag),
            };
            sources.push((
                source_evidence(plain),
                format!("range={label} plain[{plain_diag}]"),
            ));
        }
        (Err(reason), diag) if reason == ProbeUnknown::PropertyAcquireFailed => {
            // 普通属性获取异常（Edge 实测 E_FAIL）：不泛化
            // 成缺失，先看枚举证据（见
            // `plain_absent_by_enumeration`）。枚举只建一次、
            // 三个范围共用；扫值按当前范围做。
            let snapshot = enumerated.get_or_insert_with(|| enumerate_properties(context));
            let (found, value_failures) = scan_enumerated_input_scopes(snapshot, ec, range);
            let enum_diag = format!(
                "{diag} enum[{} found={} value_failures={value_failures}]",
                snapshot.diag,
                found.len()
            );
            let _ = reason;
            // 保守聚合（`enumeration_evidence`）：只有严格
            // 空枚举证实缺失；未完成 / 读值失败 / 非空无
            // 身份一律未知，已读私密优先。指纹只并已读
            // 私密值，未确认身份的普通值不进指纹。
            let found_evidence: Vec<RangeEvidence> = found
                .iter()
                .map(|result| source_evidence(result.clone()).0)
                .collect();
            for evidence in enumeration_evidence(
                snapshot.completed,
                snapshot.properties.len(),
                &found_evidence,
                value_failures,
            ) {
                let values = if evidence == RangeEvidence::Secret {
                    found
                        .iter()
                        .flat_map(|result| source_evidence(result.clone()).1)
                        .collect()
                } else {
                    Vec::new()
                };
                sources.push((
                    (evidence, values),
                    format!("range={label} plain[{enum_diag}]"),
                ));
            }
        }
        (Err(reason), diag) => {
            sources.push((
                source_evidence(Err(reason)),
                format!("range={label} plain[{diag}]"),
            ));
        }
    }
    sources
}

/// `EnumProperties` 的一次快照：枚举到的全部属性对象、
/// 是否成功遍历结束、脱敏诊断。只在普通属性获取异常时
/// 建，同一轮探针的三个范围共用。
struct EnumeratedProperties {
    properties: Vec<ITfProperty>,
    completed: bool,
    diag: String,
}

/// 枚举上限：正常上下文属性个数是十量级，超过说明枚举
/// 形状异常，按没走完处理（保持 Unknown），不无限扫。
const MAX_ENUMERATED_PROPERTIES: usize = 512;

/// 原始调用 `EnumProperties` 并遍历到结束。枚举出的
/// `ITfProperty` 没有 GUID getter（`GetType` 给的是
/// 属性样式类别，不是属性 GUID），所以身份靠当前范围
/// 的值认：值是 `ITfInputScope` 的就是输入作用域属性
/// （见 `scan_enumerated_input_scopes`）。
fn enumerate_properties(context: &ITfContext) -> EnumeratedProperties {
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: context 是活的 ITfContext，raw 是可写的 out 槽；
    // 返回的枚举器（若有）按 COM 规则由调用方持有。
    let hr = unsafe { (context.vtable().EnumProperties)(context.as_raw(), &mut raw) };
    if hr.0 != 0 || raw.is_null() {
        if !raw.is_null() {
            drop(unsafe { IEnumTfProperties::from_raw(raw) });
        }
        return EnumeratedProperties {
            properties: Vec::new(),
            completed: false,
            diag: format!(
                "hr={:#010x} ptr={} count=0 completed=false",
                hr.0 as u32,
                if raw.is_null() { "null" } else { "nonnull" }
            ),
        };
    }
    let enumerator = unsafe { IEnumTfProperties::from_raw(raw) };
    let mut properties: Vec<ITfProperty> = Vec::new();
    let mut completed = false;
    let mut next_hr = 0i32;
    loop {
        if properties.len() >= MAX_ENUMERATED_PROPERTIES {
            break;
        }
        let mut batch: [*mut core::ffi::c_void; 16] = [std::ptr::null_mut(); 16];
        let mut fetched = 0u32;
        // SAFETY: enumerator 是活接口，batch / fetched 是
        // 可写的 out 槽；fetched 个对象由调用方持有。
        let hr = unsafe {
            (enumerator.vtable().Next)(
                enumerator.as_raw(),
                batch.len() as u32,
                batch.as_mut_ptr(),
                &mut fetched,
            )
        };
        next_hr = hr.0;
        if classify_enum_next(hr.0, fetched, batch.len() as u32) == EnumNext::Failed {
            // 枚举出错 / 返回形状矛盾：没走完。已取到的
            // 对象仍要释放（转成接口类型随 Vec 一起 drop）。
            for slot in batch.iter().take((fetched as usize).min(batch.len())) {
                if !slot.is_null() {
                    properties.push(unsafe { ITfProperty::from_raw(*slot) });
                }
            }
            break;
        }
        let mut shape_ok = true;
        for slot in batch.iter().take(fetched as usize) {
            if slot.is_null() {
                shape_ok = false;
            } else {
                properties.push(unsafe { ITfProperty::from_raw(*slot) });
            }
        }
        if !shape_ok {
            break;
        }
        if classify_enum_next(hr.0, fetched, batch.len() as u32) == EnumNext::Complete {
            // 严格 S_FALSE 短取才算完整结束；S_OK 短取等
            // 不规范形状已在上面按失败处理。
            completed = true;
            break;
        }
    }
    EnumeratedProperties {
        diag: format!(
            "hr=0x00000000 next_hr={:#010x} count={} completed={completed}",
            next_hr as u32,
            properties.len()
        ),
        properties,
        completed,
    }
}

/// 在当前范围扫枚举属性的值：值是 `ITfInputScope` 的
/// 收集其作用域结果（读列表失败也算找到、按异常聚合）；
/// 值是其它类型 / `VT_EMPTY` 的不是输入作用域属性；
/// `GetValue` 报错 / 转接口失败的属性在当前范围给不出
/// 值、计入 `value_failures`，参与保守聚合否决缺失 /
/// 普通结论（见 `enumeration_evidence`）。
fn scan_enumerated_input_scopes(
    snapshot: &EnumeratedProperties,
    ec: u32,
    range: &ITfRange,
) -> (Vec<Result<Vec<InputScope>, ProbeUnknown>>, usize) {
    let mut found = Vec::new();
    let mut value_failures = 0usize;
    for property in &snapshot.properties {
        let Ok(property) = property.cast::<ITfReadOnlyProperty>() else {
            value_failures += 1;
            continue;
        };
        match read_input_scope_value(&property, ec, range).0 {
            ScopeRead::Found(result) => found.push(result),
            ScopeRead::NotInputScope(_) => {}
            ScopeRead::GetValueFailed => value_failures += 1,
        }
    }
    (found, value_failures)
}

/// 范围形状诊断：只记空 / 非空与原始 HRESULT，不读
/// 文本、不记长度（长度也可能泄露字段内容量级）。
/// 矩阵靠它核对证据确实来自同字段非空选择范围，而
/// 不是折叠插入点。debug 关时不做任何额外 COM 工作，
/// 与 `track_properties_diag` 同口径。
fn range_shape_diag(ec: u32, range: &ITfRange) -> String {
    if !crate::com::log::enabled() {
        return "off".to_owned();
    }
    let mut empty = windows::core::BOOL(0);
    // SAFETY: range 是活接口，empty 是可写的 out 槽。
    let hr = unsafe { (range.vtable().IsEmpty)(range.as_raw(), ec, &mut empty) };
    if hr.0 != 0 {
        return format!("empty_hr={:#010x} empty=unknown", hr.0 as u32);
    }
    format!("empty_hr=0x00000000 empty={}", empty.as_bool())
}

/// 探查 `TrackProperties` 对同一当前范围的应用属性
/// GUID 能否可靠读出输入作用域（B18 普通证据路径）。
/// 只进诊断、不参与定级：真机证实其值与当前字段绑定
/// 且普通 / 密码 / 未知可分之前，不凭它放行。
/// 契约：返回的只读属性 `GetValue` 给的是
/// `IEnumTfPropertyValue`（VT_UNKNOWN），须严格枚举
/// `TF_PROPERTYVAL`、认 `guidId == GUID_PROP_INPUTSCOPE`
/// 的内层 `varValue`（VT_UNKNOWN → `ITfInputScope`）；
/// 直接把外层 VT_UNKNOWN 当作用域是错的。debug 关时
/// 不做任何额外 COM 工作。
fn track_properties_diag(context: &ITfContext, ec: u32, range: &ITfRange) -> String {
    if !crate::com::log::enabled() {
        return "off".to_owned();
    }
    let app_guids: [*const windows::core::GUID; 1] = [&GUID_PROP_INPUTSCOPE];
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: context 是活接口，app_guids / raw 是可读 /
    // 可写的槽；返回对象（若有）下面持有或释放。
    let hr = unsafe {
        (context.vtable().TrackProperties)(
            context.as_raw(),
            std::ptr::null(),
            0,
            app_guids.as_ptr(),
            1,
            &mut raw,
        )
    };
    if hr.0 != 0 || raw.is_null() {
        if !raw.is_null() {
            drop(unsafe { ITfReadOnlyProperty::from_raw(raw) });
        }
        return format!(
            "hr={:#010x} ptr={}",
            hr.0 as u32,
            if raw.is_null() { "null" } else { "nonnull" }
        );
    }
    let property = unsafe { ITfReadOnlyProperty::from_raw(raw) };
    let mut value = windows::Win32::System::Variant::VARIANT::default();
    // SAFETY: property / range 是活接口，value 是可写的 out 槽。
    let get_hr =
        unsafe { (property.vtable().GetValue)(property.as_raw(), ec, range.as_raw(), &mut value) };
    if get_hr.0 != 0 {
        // SAFETY: value 本函数初始化，失败时清理无副作用。
        let _ = unsafe { VariantClear(&mut value) };
        return format!("hr=0x00000000 getvalue_hr={:#010x}", get_hr.0 as u32);
    }
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal。
    let (enumerator, vt) = unsafe {
        let inner = &value.Anonymous.Anonymous;
        let enumerator = if inner.vt == VT_UNKNOWN {
            inner
                .Anonymous
                .punkVal
                .as_ref()
                .and_then(|unknown| unknown.cast::<IEnumTfPropertyValue>().ok())
        } else {
            None
        };
        (enumerator, inner.vt.0)
    };
    // SAFETY: value 是 GetValue 填好的有效 VARIANT，只清一次；
    // cast 已持独立引用。
    let _ = unsafe { VariantClear(&mut value) };
    let Some(enumerator) = enumerator else {
        return format!("hr=0x00000000 getvalue_hr=0x00000000 vt={vt} enum=none");
    };
    // 有限严格枚举：Next 形状口径同 EnumProperties
    // （classify_enum_next），超上限 / 形状矛盾记失败停。
    let mut diag = format!("hr=0x00000000 getvalue_hr=0x00000000 vt={vt}");
    let mut seen = 0usize;
    let mut matched = 0usize;
    loop {
        if seen >= MAX_ENUMERATED_PROPERTIES {
            diag.push_str(" enum=over_cap");
            break;
        }
        let mut batch: [TF_PROPERTYVAL; 8] = unsafe { std::mem::zeroed() };
        let mut fetched = 0u32;
        // SAFETY: enumerator 是活接口，batch / fetched 可写；
        // fetched 项的 varValue 由调用方 VariantClear。
        let next_hr = unsafe {
            (enumerator.vtable().Next)(
                enumerator.as_raw(),
                batch.len() as u32,
                batch.as_mut_ptr(),
                &mut fetched,
            )
        };
        let take = (fetched as usize).min(batch.len());
        for item in batch.iter_mut().take(take) {
            seen += 1;
            if item.guidId == GUID_PROP_INPUTSCOPE {
                matched += 1;
                diag.push_str(&track_scope_diag(&mut item.varValue));
            }
            // SAFETY: varValue 是枚举填好的有效 VARIANT，只清一次。
            let _ = unsafe { VariantClear(&mut item.varValue) };
        }
        match classify_enum_next(next_hr.0, fetched, batch.len() as u32) {
            EnumNext::Complete => {
                diag.push_str(&format!(" enum=complete seen={seen} matched={matched}"));
                break;
            }
            EnumNext::Continue => {}
            EnumNext::Failed => {
                diag.push_str(&format!(
                    " enum=failed next_hr={:#010x} fetched={fetched} seen={seen}",
                    next_hr.0 as u32
                ));
                break;
            }
        }
    }
    diag
}

/// TrackProperties 枚举中 GUID 匹配项的内层值诊断：
/// VT_UNKNOWN → ITfInputScope → 作用域值列表；形状
/// 不对只记 vt，不放行。调用方负责 VariantClear。
fn track_scope_diag(value: &mut windows::Win32::System::Variant::VARIANT) -> String {
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal。
    let (scope, vt) = unsafe {
        let inner = &value.Anonymous.Anonymous;
        let scope = if inner.vt == VT_UNKNOWN {
            inner
                .Anonymous
                .punkVal
                .as_ref()
                .and_then(|unknown| unknown.cast::<ITfInputScope>().ok())
        } else {
            None
        };
        (scope, inner.vt.0)
    };
    let Some(scope) = scope else {
        return format!(" matched_vt={vt} scope=none");
    };
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: scope 是活接口，scopes / count 可写；成功时
    // 数组由 CoTaskMem 分配、下面释放。
    let hr = unsafe { (scope.vtable().GetInputScopes)(scope.as_raw(), &mut scopes, &mut count) };
    // 与定级路径同一形状口径：count 超上限 / 非 S_OK /
    // 有个数没数组一律异常，只记 hr 与 count、不读数组
    // （诊断也不能按宿主报的个数越界读）。
    if classify_scope_list(hr.0, count, !scopes.is_null()) == ScopeListShape::Failed {
        if !scopes.is_null() {
            unsafe { CoTaskMemFree(Some(scopes.cast())) };
        }
        return format!(
            " matched_vt={vt} scopes_hr={:#010x} count={count} count_cap={MAX_INPUT_SCOPES} shape=failed",
            hr.0 as u32
        );
    }
    // SAFETY: 形状已验：count 在上限内，count>0 时数组
    // 非空且是 count 个元素的 CoTaskMem 数组。
    let values: Vec<i32> = if count == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(scopes, count as usize) }
            .iter()
            .map(|scope| scope.0)
            .collect()
    };
    if !scopes.is_null() {
        unsafe { CoTaskMemFree(Some(scopes.cast())) };
    }
    format!(" matched_vt={vt} scopes_hr=0x00000000 values={values:?}")
}

/// 原始调用 `GetAppProperty(GUID_PROP_INPUTSCOPE)`：
/// `S_FALSE` 是文档化的明确不支持（见
/// `classify_property_acquire_raw`）。
fn acquire_app_property(
    context: &ITfContext,
) -> (Result<ITfReadOnlyProperty, ProbeUnknown>, String) {
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: context 是活的 ITfContext，raw 是可写的 out 槽；
    // 返回的对象（若有）按 COM 规则由调用方持有，下面要么
    // 转成接口类型持有，要么立即释放，不泄漏不双放。
    let hr = unsafe {
        (context.vtable().GetAppProperty)(context.as_raw(), &GUID_PROP_INPUTSCOPE, &mut raw)
    };
    let diag = format!(
        "hr={:#010x} ptr={}",
        hr.0 as u32,
        if raw.is_null() { "null" } else { "nonnull" }
    );
    match classify_property_acquire_raw(hr.0, !raw.is_null(), true) {
        None => (Ok(unsafe { ITfReadOnlyProperty::from_raw(raw) }), diag),
        Some(reason) => {
            if !raw.is_null() {
                // 形状矛盾时宿主仍给了对象：释放它，不使用。
                drop(unsafe { ITfReadOnlyProperty::from_raw(raw) });
            }
            (Err(reason), diag)
        }
    }
}

/// 原始调用 `GetProperty(GUID_PROP_INPUTSCOPE)`：该方法
/// 文档没有 `S_FALSE` 语义，`S_FALSE` 按异常处理。
fn acquire_plain_property(context: &ITfContext) -> (Result<ITfProperty, ProbeUnknown>, String) {
    let mut raw: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: 同 `acquire_app_property`。
    let hr = unsafe {
        (context.vtable().GetProperty)(context.as_raw(), &GUID_PROP_INPUTSCOPE, &mut raw)
    };
    let diag = format!(
        "hr={:#010x} ptr={}",
        hr.0 as u32,
        if raw.is_null() { "null" } else { "nonnull" }
    );
    match classify_property_acquire_raw(hr.0, !raw.is_null(), false) {
        None => (Ok(unsafe { ITfProperty::from_raw(raw) }), diag),
        Some(reason) => {
            if !raw.is_null() {
                drop(unsafe { ITfProperty::from_raw(raw) });
            }
            (Err(reason), diag)
        }
    }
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

/// 一个属性在给定范围的值是不是输入作用域：枚举扫描靠
/// 它认身份，直接来源靠它分缺失与异常。
enum ScopeRead {
    /// 值是 `ITfInputScope`：作用域列表结果（取列表
    /// 失败是执行异常，不当没找到）。
    Found(Result<Vec<InputScope>, ProbeUnknown>),
    /// 值不是输入作用域（`VT_EMPTY` 没声明 / 错类型）：
    /// 原因供直接来源分缺失与形状异常。
    NotInputScope(ProbeUnknown),
    /// `GetValue` 本身报错：这个属性在当前范围给不出值。
    GetValueFailed,
}

/// 在给定范围上读属性值并取作用域列表（直接来源口径：
/// 读值失败与值形状不对都是执行异常，`VT_EMPTY` 是缺失）。
fn scopes_from_property(
    property: &ITfReadOnlyProperty,
    ec: u32,
    range: &ITfRange,
) -> (Result<Vec<InputScope>, ProbeUnknown>, String) {
    let (read, diag) = read_input_scope_value(property, ec, range);
    let result = match read {
        ScopeRead::Found(result) => result,
        ScopeRead::NotInputScope(reason) => Err(reason),
        ScopeRead::GetValueFailed => Err(ProbeUnknown::PropertyReadFailed),
    };
    (result, diag)
}

/// 读属性值并判断是不是输入作用域。`GetValue` 走原始
/// 调用留 HRESULT 进诊断：失败码单独一类；成功码再按
/// vt 分（成功码含 `S_FALSE` 时仍看 vt，vt 不是确知
/// 作用域就不放行）。
fn read_input_scope_value(
    property: &ITfReadOnlyProperty,
    ec: u32,
    range: &ITfRange,
) -> (ScopeRead, String) {
    let mut value = windows::Win32::System::Variant::VARIANT::default();
    // SAFETY: property / range 是活接口，value 是可写的 out 槽。
    let hr =
        unsafe { (property.vtable().GetValue)(property.as_raw(), ec, range.as_raw(), &mut value) };
    if hr.0 != 0 {
        // SAFETY: value 是本函数初始化的 VARIANT；失败时
        // 宿主按 COM 约定不填，清理空值无副作用。
        let _ = unsafe { VariantClear(&mut value) };
        return (
            ScopeRead::GetValueFailed,
            format!("getvalue_hr={:#010x}", hr.0 as u32),
        );
    }
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal 那个联合体成员。
    let (scope, vt) = unsafe {
        let inner = &value.Anonymous.Anonymous;
        // VT_EMPTY 是该范围没声明作用域（缺失）；其它非
        // VT_UNKNOWN 类型是值形状不对（执行异常），两者分开，
        // 不能把所有拿不到都当缺失被普通证据盖掉。
        let scope: Result<ITfInputScope, ProbeUnknown> = if inner.vt == VT_EMPTY {
            Err(ProbeUnknown::NoScopeDeclared)
        } else if inner.vt != VT_UNKNOWN {
            Err(ProbeUnknown::ValueNotInputScope)
        } else {
            inner
                .Anonymous
                .punkVal
                .as_ref()
                .ok_or(ProbeUnknown::ValueNotInputScope)
                .and_then(|unknown| unknown.cast().map_err(|_| ProbeUnknown::ValueNotInputScope))
        };
        (scope, inner.vt.0)
    };
    // VARIANT 无 Drop、punkVal 是 ManuallyDrop：cast 已
    // QueryInterface 持独立引用，清掉原值释放宿主那份，
    // 探针轮询不泄漏（错类型值同理释放其载荷）。
    // SAFETY: value 是 GetValue 填好的有效 VARIANT，只清一次。
    let _ = unsafe { VariantClear(&mut value) };
    let scope = match scope {
        Ok(scope) => scope,
        Err(reason) => {
            return (
                ScopeRead::NotInputScope(reason),
                format!("getvalue_hr={:#010x} vt={vt}", hr.0 as u32),
            );
        }
    };
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: scope 是活接口，scopes / count 是可写的 out 槽；
    // 成功时数组由 CoTaskMem 分配、下面释放。
    let scopes_hr =
        unsafe { (scope.vtable().GetInputScopes)(scope.as_raw(), &mut scopes, &mut count) };
    let diag = format!(
        "getvalue_hr={:#010x} vt={vt} scopes_hr={:#010x} count={count}",
        hr.0 as u32, scopes_hr.0 as u32
    );
    // 形状口径与诊断路径共用 `classify_scope_list`：
    // 非 S_OK、count 超上限、有个数没数组都是执行异常，
    // 不按宿主报的个数读数组；明确空列表属缺失。
    match classify_scope_list(scopes_hr.0, count, !scopes.is_null()) {
        ScopeListShape::Failed => {
            if !scopes.is_null() {
                unsafe { CoTaskMemFree(Some(scopes.cast())) };
            }
            return (
                ScopeRead::Found(Err(ProbeUnknown::ScopeListUnavailable)),
                format!("{diag} count_cap={MAX_INPUT_SCOPES} shape=failed"),
            );
        }
        ScopeListShape::Empty => {
            if !scopes.is_null() {
                unsafe { CoTaskMemFree(Some(scopes.cast())) };
            }
            return (ScopeRead::Found(Ok(Vec::new())), diag);
        }
        ScopeListShape::Values => {}
    }
    // SAFETY: 形状已验：count 在上限内且数组非空，是
    // count 个元素的 CoTaskMem 数组，由调用方释放。
    let list = unsafe {
        let list = std::slice::from_raw_parts(scopes, count as usize).to_vec();
        CoTaskMemFree(Some(scopes.cast()));
        list
    };
    let values: Vec<i32> = list.iter().map(|scope| scope.0).collect();
    (
        ScopeRead::Found(Ok(list)),
        format!("{diag} values={values:?}"),
    )
}
