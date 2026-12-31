//! 字段身份、代次与私密探针的纯判定（不碰 COM，单测直接测）。
//!
//! 三级判定的底线：只有探针**确知**输入作用域非私密（`Some(false)`）
//! 才算 `Ordinary`。查不到作用域（`Some(None)`，记事本等不支持
//! `GUID_PROP_INPUTSCOPE` 的应用）、探针没回来（`None`）、组句中
//! ——都不构成「普通字段」的证据，一律 `Unknown` 不放行。旧逻辑把
//! `Some((None, _))` 与组句中都强判 `Ordinary`，是 fail-open。
//!
//! 字段身份不只认 `ITfContext` 裸指针：同一上下文在浏览器 / Electron
//! 里会被不同字段复用，同一对象不同接口指针（tear-off）
//! 裸指针又可以不同——身份里的文档 / 上下文一律取规范
//! `IUnknown` 身份（`com::canonical_id`），误判换字段会
//! 清探针让真实普通 scope 消失（B18）。身份 = 文档管理器 + 上下文 + 视图窗口 +
//! 探针作用域指纹 + 失效纪元；任一变化代次递增，Server 见代次
//! 变化立即作废录音与迟到文本。焦点文档切换、上下文 push/pop、
//! 线程焦点得失走 [`invalidate`] 及时失效，不等下一拍轮询才发现。

use std::cell::Cell;

use qingjian_platform::protocol::FieldGrade;

/// 一次字段观测的身份。裸指针只作相等比较，不解引用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldIdentity {
    /// 焦点文档管理器裸指针（0 = 量不到）。
    pub(crate) document: isize,
    /// 焦点上下文裸指针（0 = 没有上下文）。
    pub(crate) context: isize,
    /// 上下文视图窗口句柄（0 = 量不到 / 无窗口控件）。
    pub(crate) view: isize,
    /// 探针查到的输入作用域指纹（0 = 没查到作用域）。
    pub(crate) scope_fingerprint: u64,
}

impl FieldIdentity {
    pub(crate) const NONE: Self = Self {
        document: 0,
        context: 0,
        view: 0,
        scope_fingerprint: 0,
    };
}

/// 输入作用域列表的证据分类（B01/B18 可信字段级证据）：
/// 只有宿主明确声明了已知非私密作用域才算普通证据。
/// 空列表、未知 / 未来作用域值、短语类作用域（负值）都不
/// 构成「非私密」证据——旧逻辑「没查出私密 = 普通」会把
/// 空列表与未知值放行，是 fail-open。私密作用域优先于一切。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeEvidence {
    /// 含密码 / PIN / 私密作用域。
    Secret,
    /// 全部是已知非私密作用域（`IS_DEFAULT` 等）。
    Ordinary,
    /// 空列表 / 含未知值：没有可信非私密证据。
    Unknown,
}

/// 私密作用域值（inputscope.h）：`IS_PASSWORD`、
/// `IS_PRIVATE`、`IS_NUMERIC_PASSWORD`、`IS_NUMERIC_PIN`、
/// `IS_ALPHANUMERIC_PIN`、`IS_ALPHANUMERIC_PIN_SET`。
/// 旧表漏了锁屏 PIN 的 `IS_ALPHANUMERIC_PIN_SET`。
const SECRET_SCOPE_VALUES: [i32; 6] = [31, 61, 63, 64, 65, 66];

/// 已知非私密作用域值域：`IS_DEFAULT`(0) 到
/// `IS_CHAT_WITHOUT_EMOJI`(68) 之间除私密值外的全部。
/// 域外值（未来新增、短语类负值）一律未知，不放行。
pub(crate) fn classify_scopes(scopes: &[i32]) -> ScopeEvidence {
    if scopes
        .iter()
        .any(|scope| SECRET_SCOPE_VALUES.contains(scope))
    {
        return ScopeEvidence::Secret;
    }
    if !scopes.is_empty() && scopes.iter().all(|scope| (0..=68).contains(scope)) {
        return ScopeEvidence::Ordinary;
    }
    ScopeEvidence::Unknown
}

/// `GetInputScopes` 返回的作用域个数上限。正常宿主给
/// 1–2 个（Chromium 至多类型 + 模式各一）；超过上限说明
/// 返回形状异常，按执行异常处理，绝不按宿主报的个数
/// 直接读数组——个数撒谎时越界读能把宿主进程带崩，
/// 诊断路径同样受此限（B18 矩阵复核）。
pub(crate) const MAX_INPUT_SCOPES: u32 = 64;

/// `GetInputScopes` 原始返回（HRESULT + count + 数组
/// 是否非空）的形状分类。诊断（TrackProperties 内层）
/// 与定级（属性值直读）共用同一口径，不许一处严一处松。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeListShape {
    /// `S_OK` 且 count=0：宿主没声明作用域（缺失）。
    Empty,
    /// `S_OK`、count 在上限内且数组非空：可读。
    Values,
    /// 非 `S_OK`（含未文档化的 `S_FALSE` 等正码）、
    /// count 超上限、或有个数却没数组：执行异常。
    Failed,
}

pub(crate) fn classify_scope_list(hresult: i32, count: u32, has_array: bool) -> ScopeListShape {
    match (hresult, count, has_array) {
        (0, 0, _) => ScopeListShape::Empty,
        (0, count, true) if count <= MAX_INPUT_SCOPES => ScopeListShape::Values,
        _ => ScopeListShape::Failed,
    }
}

/// 按探针结果定级。`probe` 外层 `None` = 没查过 / 已过期；
/// 内层 `None` = 查过但查不到作用域。两者都是未知，不是普通。
/// `composing` 只作记录：组句中不豁免、不强判，判定与非组句一致。
pub(crate) fn grade_from_probe(
    probe: Option<Option<bool>>,
    keyboard_disabled: bool,
    composing: bool,
) -> FieldGrade {
    let _ = composing;
    if keyboard_disabled {
        return FieldGrade::Private;
    }
    match probe {
        Some(Some(true)) => FieldGrade::Private,
        Some(Some(false)) => FieldGrade::Ordinary,
        Some(None) | None => FieldGrade::Unknown,
    }
}

/// 一次探针请求前后的复核条件（B18 首按）：请求发出去后，
/// 回调可能在 `RequestEditSession` 返回前就同步落地
/// （`TF_ES_READ` 未指定 `TF_ES_ASYNC` / `TF_ES_SYNC`，
/// Microsoft 文档允许回调在请求返回前执行），探针缓存
/// 已经是新结果，调用方若仍用请求前读到的局部值定级，
/// 首按必然先 `Unknown`、下一拍才 `Ordinary`（真机日志：
/// 热键 down 时 `Unknown` 代次 +1，诊断里普通作用域探针
/// age=0，随即 `Ordinary` 代次再 +1）。所以请求后必须
/// 重读实际最新探针，但只在复核条件全过时才认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeRefreshGuards {
    /// 请求前后失效纪元没变（期间没切字段 / 失焦失效）。
    pub(crate) epoch_unchanged: bool,
    /// 请求后当前焦点上下文仍是请求时那个上下文。
    pub(crate) context_unchanged: bool,
    /// 请求后复查的禁键盘三态：`Some(true)` 禁用、
    /// `Some(false)` 确知没禁、`None` 读不到。
    pub(crate) keyboard_disabled_after: Option<bool>,
    /// 请求后共享私密标志（回调查出私密会置真）。
    pub(crate) shared_private_after: bool,
    /// 请求本身失败（会话没受理成）。
    pub(crate) request_failed: bool,
}

/// 探针请求后按重读结果定级。`pre` / `post` 是请求前 /
/// 请求后重读的新鲜探针 `(结果, 作用域指纹)`，外层
/// `None` = 没查过 / 已过期，内层 `None` = 查不到作用域。
///
/// - 同步回调已落地普通作用域且复核全过：本拍即
///   `Ordinary`，首按不再白等一拍。
/// - 回调查出私密、共享私密置真、或复查禁键盘：`Private`，
///   普通证据不许盖掉。
/// - 异步还没回来 / 超时没落地（`post` 为 `None`）：
///   `Unknown`，不拿请求前的 `None` 或已过期值放行；
///   请求前那份若仍新鲜，重读时它还在缓存里，`post`
///   自然带着它，不需要回退用 `pre`。
/// - 请求中纪元 / 焦点上下文变了（切字段、迟到回调落到
///   新字段上）：`Unknown`，重读到的普通证据整份不认，
///   字段隔离不为首按让路。
/// - 请求失败：不升级，也不回退信任请求前那份——`pre`
///   只在请求前那一刻新鲜，请求耗时可能已越过 TTL，
///   现场上下文 / 代次也可能已变（复核在上面先拦）。
///   只有请求后重读仍在新鲜期内、且与 `pre` 完全一致
///   （同一结果同一指纹）才保留旧证据；重读为空（已
///   过期 / 被清）、或重读与 `pre` 不同（失败期间落了
///   新结果，不凭失败升级），一律 `Unknown`。例外：
///   重读查出私密照样 `Private`，取消信号不降级。
pub(crate) fn resolve_probe_refresh(
    pre: Option<(Option<bool>, u64)>,
    post: Option<(Option<bool>, u64)>,
    guards: ProbeRefreshGuards,
) -> (FieldGrade, u64) {
    if guards.shared_private_after || guards.keyboard_disabled_after == Some(true) {
        let fingerprint = post.or(pre).map_or(0, |(_, fingerprint)| fingerprint);
        return (FieldGrade::Private, fingerprint);
    }
    if !guards.epoch_unchanged || !guards.context_unchanged {
        return (FieldGrade::Unknown, 0);
    }
    if guards.keyboard_disabled_after.is_none() {
        return (FieldGrade::Unknown, 0);
    }
    if guards.request_failed {
        // 请求失败后 `pre` 不再是当前证据：它只在请求前
        // 新鲜，请求本身可能耗过 TTL。重读 `post` 才是
        // 请求后这一刻的新鲜期复核（调用方以同一 TTL
        // 重读）；`post` 与 `pre` 完全一致才证明旧证据
        // 此刻仍新鲜且现场未变，其余一律 Unknown，
        // 不拿过期 / 已失效的普通证据放行。
        return match (pre, post) {
            (_, Some((Some(true), fingerprint))) => (FieldGrade::Private, fingerprint),
            (Some(before), Some(after)) if before == after => {
                (grade_from_probe(Some(before.0), false, false), before.1)
            }
            _ => (FieldGrade::Unknown, 0),
        };
    }
    match post {
        Some((result, fingerprint)) => (grade_from_probe(Some(result), false, false), fingerprint),
        None => (FieldGrade::Unknown, 0),
    }
}

/// 代次跟踪：身份 / 等级 / 纪元任一变化就递增。
/// 首次观测从 1 起（0 留给「从没报过」，Server 据此区分）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct FieldTracker {
    observed: Option<(FieldIdentity, FieldGrade, u64)>,
    generation: u64,
    epoch: u64,
}

impl FieldTracker {
    pub(crate) const fn new() -> Self {
        Self {
            observed: None,
            generation: 0,
            epoch: 0,
        }
    }

    /// 记一次观测，返回当前代次。同身份同等级同纪元不递增，
    /// 否则递增——包括从普通切到同上下文的另一个字段（身份变）、
    /// 等级翻转、以及失效后回到原字段（纪元变）。
    pub(crate) fn observe(&mut self, identity: FieldIdentity, grade: FieldGrade) -> u64 {
        let current = (identity, grade, self.epoch);
        if self.observed != Some(current) {
            self.generation = self.generation.wrapping_add(1).max(1);
            self.observed = Some(current);
        }
        self.generation
    }

    /// 及时失效：焦点 / 上下文栈变化时调。下一次观测哪怕身份与
    /// 等级都与失效前相同，代次也必须递增，迟到探针与 Final
    /// 不能凭旧代次落回「看起来同一个」的字段。
    pub(crate) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.observed = None;
    }
}

/// 探针查不到作用域的原因：只进日志帮真机定位是哪一步断的。
/// 缺失（宿主没给这个范围声明作用域）与执行异常（查的时候
/// 出错）必须分开：聚合时缺失可被另一范围的普通证据补上，
/// 执行异常不行——出错的那个范围可能正是私密声明所在，
/// 拿普通证据盖掉它就是 fail-open（见
/// [`aggregate_range_evidence`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeUnknown {
    /// 选区拿不到（顶层上下文选区在子上下文、空上下文等）。
    NoSelection,
    /// 属性来源明确不支持 `GUID_PROP_INPUTSCOPE`
    /// （`E_NOTIMPL` / `E_NOINTERFACE` / `TF_E_NOPROVIDER`
    /// 等，见 [`classify_property_acquire`]）：该来源没声明，
    /// 属明确缺失，可被另一来源的普通证据补上。
    PropertyUnsupported,
    /// 属性来源获取失败且不是明确不支持（`E_FAIL`、断开、
    /// 锁定等）：执行异常。旧逻辑把 `GetAppProperty` /
    /// `GetProperty` 获取失败统当缺失，前一来源失败后
    /// fallback 查到普通就放行——失败的来源可能正是私密
    /// 声明所在，普通证据不许盖掉它。
    PropertyAcquireFailed,
    /// 普通属性 `GetProperty(GUID_PROP_INPUTSCOPE)` 获取
    /// 失败（Edge 实测 `E_FAIL`），但 `EnumProperties`
    /// 成功遍历结束、且枚举出的属性里没有任何一个在当前
    /// 范围给出 `ITfInputScope` 值：普通属性确实不存在，
    /// 属明确缺失。注意这不是把 `E_FAIL` 泛化成缺失——
    /// 枚举没走完 / 枚举失败 / 找到输入作用域值时都不用
    /// 这个原因，前者保持获取异常、后者按读到的值严格
    /// 聚合（见 [`plain_absent_by_enumeration`]）。
    PlainPropertyAbsent,
    /// 属性值是 `VT_EMPTY`：该范围没设作用域，属缺失。
    NoScopeDeclared,
    /// 作用域列表为空：宿主没声明任何作用域，属缺失。
    EmptyScopeList,
    /// 属性读值执行失败（`GetValue` 报错）：执行异常，
    /// 不是「没声明」。
    PropertyReadFailed,
    /// 属性值不是 `ITfInputScope`（非空的错类型 / 空指针 /
    /// 转接口失败）：执行异常，不是 `VT_EMPTY` 缺失。
    ValueNotInputScope,
    /// `GetInputScopes` 失败或返回空数组：执行异常。
    ScopeListUnavailable,
    /// 选区范围克隆 / 折叠失败：这个范围根本没查成，
    /// 执行异常，不能静默省略当它没声明。
    RangeUnavailable,
    /// 作用域含未知 / 未来值：无法确知非私密，不放行。
    UnknownScopeValue,
}

impl ProbeUnknown {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NoSelection => "no-selection",
            Self::PropertyUnsupported => "property-unsupported",
            Self::PropertyAcquireFailed => "property-acquire-failed",
            Self::PlainPropertyAbsent => "plain-property-absent",
            Self::NoScopeDeclared => "no-scope-declared",
            Self::EmptyScopeList => "empty-scope-list",
            Self::PropertyReadFailed => "property-read-failed",
            Self::ValueNotInputScope => "value-not-input-scope",
            Self::ScopeListUnavailable => "scope-list-unavailable",
            Self::RangeUnavailable => "range-unavailable",
            Self::UnknownScopeValue => "unknown-scope-value",
        }
    }

    /// 宿主没给这个范围声明作用域（缺失），不是查询出错。
    pub(crate) fn is_missing(self) -> bool {
        matches!(
            self,
            Self::PropertyUnsupported
                | Self::PlainPropertyAbsent
                | Self::NoScopeDeclared
                | Self::EmptyScopeList
        )
    }
}

/// 属性来源获取失败的 HRESULT 分类：只有明确表示「这个
/// 来源不支持该属性」的码才算缺失，其余一律执行异常。
/// `GetAppProperty` / `GetProperty` 失败本身不证明宿主没
/// 声明作用域——断开、锁定、内部错误同样会失败，把它们
/// 当缺失再被另一来源的普通证据补上就是 fail-open。
/// 码值取 Win32 / TSF 头文件：`E_NOTIMPL`、`E_NOINTERFACE`、
/// `TF_E_NOPROVIDER`、`TF_E_NOINTERFACE`。
pub(crate) fn classify_property_acquire(hresult: i32) -> ProbeUnknown {
    match hresult as u32 {
        0x8000_4001 | 0x8000_4002 | 0x8004_0503 | 0x8004_0204 => ProbeUnknown::PropertyUnsupported,
        _ => ProbeUnknown::PropertyAcquireFailed,
    }
}

/// 属性来源原始返回（HRESULT + out 指针是否非空）的分类，
/// 返回 `None` 表示确已拿到属性对象、可继续读值。
///
/// 必须看原始返回，不能只看 windows crate 高层包装的
/// `Result`：`GetAppProperty` 按 Microsoft 文档以 `S_FALSE`
/// 表示「上下文属主不支持该属性」，此时 out 指针为空；
/// 包装把成功码走 `Type::from_abi`，空指针折成一个合成
/// 错误码，原始 `S_FALSE` 就丢了，明确不支持被误记成
/// 获取异常，另一来源查到的普通证据也被它盖掉判
/// `Unknown`（B18：Edge 普通框热键已到 DLL、恒
/// `property-acquire-failed`）。`GetProperty` 文档没有
/// `S_FALSE` 语义（只有 `S_OK` 与错误码），它的
/// `S_FALSE` 不算明确不支持。
///
/// 其余形状一律 fail-closed：`S_OK` 却没给对象、给对象
/// 却报失败 / `S_FALSE`、未文档化的正码，都不是可信的
/// 「没声明」，更不许把一般 `E_POINTER` / `E_FAIL`
/// 当普通或缺失放行；失败码且没给对象才按
/// [`classify_property_acquire`] 分明确不支持与异常。
pub(crate) fn classify_property_acquire_raw(
    hresult: i32,
    has_property: bool,
    s_false_is_unsupported: bool,
) -> Option<ProbeUnknown> {
    match (hresult, has_property) {
        (0, true) => None,
        (1, false) if s_false_is_unsupported => Some(ProbeUnknown::PropertyUnsupported),
        (code, false) if code < 0 => Some(classify_property_acquire(code)),
        _ => Some(ProbeUnknown::PropertyAcquireFailed),
    }
}

/// 普通属性获取失败时，枚举证据能不能把它证实为缺失。
///
/// Microsoft 文档里 `GUID_PROP_INPUTSCOPE` 的权威来源是
/// 应用属性 `GetAppProperty`（宿主经 `ITfContextOwner` /
/// `ITextStoreACP` 给当前字段的作用域）；`GetProperty`
/// 是另一个可写的文本属性，部分宿主 / 文本服务把作用域
/// 报在那边，所以两来源都查、严格聚合。但 Edge 实测
/// 普通框 `GetProperty` 恒 `E_FAIL`：只按获取异常处理，
/// 应用属性给出的普通证据永远被它盖掉判 `Unknown`
/// （B18），密码框却因私密优先判对。`E_FAIL` 本身不
/// 证明缺失（断开 / 锁定同样失败），不能泛化；只有
/// `EnumProperties` 成功遍历结束、且没有任何枚举属性
/// 在当前范围给出 `ITfInputScope` 值，才证实普通属性
/// 不存在。枚举失败 / 没走完保持获取异常；找到输入
/// 作用域值时不用缺失结论，调用方按读到的值严格聚合
/// （私密胜、未知值不放行）。非空枚举无属性身份可核，
/// 只认严格空枚举（见函数内口径与 [`enumeration_evidence`]）。
pub(crate) fn plain_absent_by_enumeration(
    enumeration_completed: bool,
    property_count: usize,
    value_failures: usize,
) -> bool {
    // 保守口径（B18 复核）：枚举出的属性没有 GUID 身份
    // 可核（`GetType` 是样式类别、不是属性 GUID），非空
    // 枚举里任一属性都可能是输入作用域属性而值恰好读
    // 不出 / 不是作用域形状，无法证实它不存在。只有严格
    // 空枚举（完整走完、零属性、零读值失败）才证实缺失。
    enumeration_completed && property_count == 0 && value_failures == 0
}

/// `IEnumTfProperties::Next` 一批返回的严格分类。文档
/// 口径：取满一批 `S_OK`，取不满（含取空）`S_FALSE`。
/// 其余形状（`S_OK` 短取、`S_FALSE` 取满、未文档化正
/// 码、失败码、`fetched` 超过请求数）一律枚举失败、
/// 不算走完，不许把不规范返回当遍历结束证实缺失。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnumNext {
    /// 取满一批，继续取。
    Continue,
    /// 取不满一批，枚举完整结束。
    Complete,
    /// 返回形状不规范 / 失败，枚举没走完。
    Failed,
}

pub(crate) fn classify_enum_next(hresult: i32, fetched: u32, requested: u32) -> EnumNext {
    match (hresult, fetched) {
        (0, fetched) if fetched == requested && requested > 0 => EnumNext::Continue,
        (1, fetched) if fetched < requested => EnumNext::Complete,
        _ => EnumNext::Failed,
    }
}

/// 普通属性获取异常时，枚举扫描结果转证据（保守口径）。
///
/// - 已读到私密作用域：私密优先，其余不完整 / 失败不
///   改变私密结论。
/// - 严格空枚举：缺失（见 [`plain_absent_by_enumeration`]）。
/// - 其余一律未知：枚举没走完、读值 / 转接口失败、或
///   非空枚举无法确认属性身份时，读到的「普通 / 空列
///   表」降为未知值，不当普通证据；没读到任何作用域
///   值时记获取异常。普通证据不许盖掉这些未知。
pub(crate) fn enumeration_evidence(
    enumeration_completed: bool,
    property_count: usize,
    found: &[RangeEvidence],
    value_failures: usize,
) -> Vec<RangeEvidence> {
    if found.contains(&RangeEvidence::Secret) {
        return vec![RangeEvidence::Secret];
    }
    if plain_absent_by_enumeration(enumeration_completed, property_count, value_failures)
        && found.is_empty()
    {
        return vec![RangeEvidence::Missing(ProbeUnknown::PlainPropertyAbsent)];
    }
    let mut evidence: Vec<RangeEvidence> = found
        .iter()
        .map(|item| match item {
            RangeEvidence::Ordinary | RangeEvidence::Missing(_) => RangeEvidence::UnknownValue,
            other => *other,
        })
        .collect();
    if !enumeration_completed || value_failures > 0 || evidence.is_empty() {
        evidence.push(RangeEvidence::Failed(ProbeUnknown::PropertyAcquireFailed));
    }
    evidence
}

/// 一个范围的作用域证据（选区 / 起点 / 终点各一份）。
/// 同一范围的两个属性来源（应用属性 / 普通属性）各一份
/// 证据一起聚合：来源冲突（一个普通一个私密）私密胜，
/// 任一来源执行异常不被另一来源的普通盖掉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeEvidence {
    /// 含私密作用域。
    Secret,
    /// 已知非私密作用域。
    Ordinary,
    /// 该范围没声明作用域（缺失）。
    Missing(ProbeUnknown),
    /// 作用域含未知 / 未来值。
    UnknownValue,
    /// 查询执行异常（读值 / 取列表失败、值形状不对）。
    Failed(ProbeUnknown),
}

/// 三个范围的证据聚合（纯函数，任意顺序结果一致）：
/// 任一私密即私密（私密优先于未知与异常）；否则含未知值
/// 或执行异常一律未知——前一范围的缺失 / 空列表不许遮蔽
/// 后一范围的未知值，普通证据也不许盖掉执行异常；只有
/// 「至少一处普通、其余全是缺失」才确知普通。返回的
/// 原因按未知值 > 执行异常 > 缺失取，供日志定位。
pub(crate) fn aggregate_range_evidence(
    ranges: &[RangeEvidence],
) -> (Option<bool>, Option<ProbeUnknown>) {
    let mut saw_secret = false;
    let mut saw_ordinary = false;
    let mut saw_unknown_value = false;
    let mut first_failed: Option<ProbeUnknown> = None;
    let mut first_missing: Option<ProbeUnknown> = None;
    for range in ranges {
        match range {
            RangeEvidence::Secret => saw_secret = true,
            RangeEvidence::Ordinary => saw_ordinary = true,
            RangeEvidence::UnknownValue => saw_unknown_value = true,
            RangeEvidence::Failed(reason) => {
                if first_failed.is_none() {
                    first_failed = Some(*reason);
                }
            }
            RangeEvidence::Missing(reason) => {
                if first_missing.is_none() {
                    first_missing = Some(*reason);
                }
            }
        }
    }
    if saw_secret {
        return (Some(true), None);
    }
    if saw_unknown_value {
        return (None, Some(ProbeUnknown::UnknownScopeValue));
    }
    if let Some(reason) = first_failed {
        return (None, Some(reason));
    }
    if saw_ordinary {
        return (Some(false), None);
    }
    (None, first_missing)
}

/// 禁键盘两个 compartment flag 的三态聚合：任一确知为真
/// 即禁用（另一项读不到不许把已知禁用丢掉，按键透传与
/// 语音定级都认这个真）；两者确知为假才确知没禁；其余
/// （一项假一项读不到 / 都读不到）为未知。
pub(crate) fn aggregate_keyboard_flags(
    disabled: Option<bool>,
    empty_context: Option<bool>,
) -> Option<bool> {
    match (disabled, empty_context) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// 在途探针多久没回来才允许同上下文重发取代它。与探针缓存新鲜期
/// （700 ms）同量级：短于它重发只会把还没落地的结果打成迟到。
pub(crate) const PROBE_INFLIGHT_TIMEOUT_MS: u64 = 700;

/// 私密探针的序号门：只认最后一次请求的探针结果。
/// 旧探针迟到（请求后字段已换、或已被更新的探针取代）直接丢弃，
/// 不许它把新字段的私密判定改回旧值、也不许它误报 Privacy
/// 掐掉新字段的录音。失效纪元变化同样让在途探针作废。
///
/// 同上下文已有在途探针时不重发：组句 / 语音轮询每 80 ms 调
/// `field_grade`，缓存一过 300 ms 就续查，若每次续查都递增序号，
/// 异步编辑会话只要慢过一拍（Chromium / Electron 渲染忙时常见），
/// 结果回来时已被下一记取代而丢弃，缓存永远刷不上、等级恒
/// `Unknown`，语音唤不起。去重后在途那记有完整超时窗口落地；
/// 换上下文 / 失效 / 超时仍立即取代，迟到拒绝不变。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeGate {
    latest: u64,
    epoch: u64,
    /// 在途探针 `(序号, 上下文裸指针, 请求时刻 ms)`；落地 / 失效清掉。
    inflight: Option<(u64, isize, u64)>,
}

impl ProbeGate {
    pub(crate) const fn new() -> Self {
        Self {
            latest: 0,
            epoch: 0,
            inflight: None,
        }
    }

    /// 发起一次探针，返回 `(序号, 请求时纪元)`（序号从 1 起）。
    /// 同上下文在途探针未超时返回 `None`：不发新会话、也不取代
    /// 在途那记，调用方按「已在查」处理。换上下文立即取代。
    pub(crate) fn request(&mut self, context: isize, now_ms: u64) -> Option<(u64, u64)> {
        if let Some((_, inflight_context, requested_at)) = self.inflight
            && inflight_context == context
            && now_ms.saturating_sub(requested_at) < PROBE_INFLIGHT_TIMEOUT_MS
        {
            return None;
        }
        self.latest = self.latest.wrapping_add(1).max(1);
        self.inflight = Some((self.latest, context, now_ms));
        Some((self.latest, self.epoch))
    }

    /// 这记探针结果还能不能落：序号必须是最新、且请求后没失效过。
    /// 能落就清在途标记，下一拍续查可以立即发。
    pub(crate) fn accept(&mut self, sequence: u64, epoch_at_request: u64) -> bool {
        let accepted = sequence != 0 && sequence == self.latest && epoch_at_request == self.epoch;
        if accepted {
            self.inflight = None;
        }
        accepted
    }

    /// 会话没受理成（`RequestEditSession` 失败）：清在途标记，
    /// 下一拍立刻重试，不被超时窗口堵住。
    pub(crate) fn abandon(&mut self, sequence: u64) {
        if self
            .inflight
            .is_some_and(|(inflight, _, _)| inflight == sequence)
        {
            self.inflight = None;
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.inflight = None;
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
}

thread_local! {
    static TRACKER: Cell<FieldTracker> = const { Cell::new(FieldTracker::new()) };
    static PROBE_GATE: Cell<ProbeGate> = const { Cell::new(ProbeGate::new()) };
}

/// 记一次字段观测并返回代次（`field_grade` 每拍调）。
pub(crate) fn observe(identity: FieldIdentity, grade: FieldGrade) -> u64 {
    TRACKER.with(|slot| {
        let mut tracker = slot.get();
        let generation = tracker.observe(identity, grade);
        slot.set(tracker);
        generation
    })
}

/// 字段身份及时失效：代次纪元与探针门一起失效。
/// 焦点文档切换、上下文 push/pop、线程焦点得失时调。
pub(crate) fn invalidate() {
    TRACKER.with(|slot| {
        let mut tracker = slot.get();
        tracker.invalidate();
        slot.set(tracker);
    });
    PROBE_GATE.with(|slot| {
        let mut gate = slot.get();
        gate.invalidate();
        slot.set(gate);
    });
}

/// 发起探针：返回 `(序号, 请求时纪元)`，结果回来时凭它过门。
/// 同上下文已有未超时的在途探针返回 `None`，不重复发会话。
pub(crate) fn probe_request(context: isize, now_ms: u64) -> Option<(u64, u64)> {
    PROBE_GATE.with(|slot| {
        let mut gate = slot.get();
        let requested = gate.request(context, now_ms);
        slot.set(gate);
        requested
    })
}

/// 迟到探针过门检查：被取代 / 已失效的探针结果不许落。
pub(crate) fn probe_accept(sequence: u64, epoch_at_request: u64) -> bool {
    PROBE_GATE.with(|slot| {
        let mut gate = slot.get();
        let accepted = gate.accept(sequence, epoch_at_request);
        slot.set(gate);
        accepted
    })
}

/// 探针会话没受理成：清在途标记，下一拍重试。
pub(crate) fn probe_abandon(sequence: u64) {
    PROBE_GATE.with(|slot| {
        let mut gate = slot.get();
        gate.abandon(sequence);
        slot.set(gate);
    });
}

/// 当前失效纪元：锚点补发这类「请求时字段」会话记下它，
/// 执行时纪元变了说明字段已换，整份丢弃。
pub(crate) fn current_epoch() -> u64 {
    PROBE_GATE.with(|slot| slot.get().epoch())
}

/// 请求时纪元是否仍是当前纪元（期间没失效过）。
pub(crate) fn epoch_current(epoch_at_request: u64) -> bool {
    current_epoch() == epoch_at_request
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(context: isize, fingerprint: u64) -> FieldIdentity {
        FieldIdentity {
            document: 10,
            context,
            view: 20,
            scope_fingerprint: fingerprint,
        }
    }

    #[test]
    fn only_confirmed_non_secret_scope_is_ordinary() {
        // 确知非私密作用域才普通；私密作用域 / 禁键盘是私密。
        assert_eq!(
            grade_from_probe(Some(Some(false)), false, false),
            FieldGrade::Ordinary
        );
        assert_eq!(
            grade_from_probe(Some(Some(true)), false, false),
            FieldGrade::Private
        );
        assert_eq!(
            grade_from_probe(Some(Some(false)), true, false),
            FieldGrade::Private
        );
        // 查不到作用域（Some(None)）是未知，不是普通（旧 fail-open）。
        assert_eq!(
            grade_from_probe(Some(None), false, false),
            FieldGrade::Unknown
        );
        // 探针没回来同样未知。
        assert_eq!(grade_from_probe(None, false, false), FieldGrade::Unknown);
    }

    #[test]
    fn scope_evidence_requires_known_non_secret_scope() {
        // 已知非私密作用域（IS_DEFAULT / IS_TEXT / IS_SEARCH）是普通证据。
        assert_eq!(classify_scopes(&[0]), ScopeEvidence::Ordinary);
        assert_eq!(classify_scopes(&[57, 50]), ScopeEvidence::Ordinary);
        // 私密作用域优先：混在普通作用域里也判私密，
        // 含旧表漏掉的锁屏 PIN（66）。
        for secret in [31, 61, 63, 64, 65, 66] {
            assert_eq!(
                classify_scopes(&[0, secret]),
                ScopeEvidence::Secret,
                "secret scope {secret} must win"
            );
        }
        // 空列表不是普通证据（旧 fail-open：GetInputScopes
        // 返回空数组被当「没查出私密 = 普通」放行）。
        assert_eq!(classify_scopes(&[]), ScopeEvidence::Unknown);
        // 未知 / 未来值、短语类负值不放行，哪怕混着 IS_DEFAULT。
        assert_eq!(classify_scopes(&[999]), ScopeEvidence::Unknown);
        assert_eq!(classify_scopes(&[0, 999]), ScopeEvidence::Unknown);
        assert_eq!(classify_scopes(&[-1]), ScopeEvidence::Unknown);
        assert_eq!(classify_scopes(&[69]), ScopeEvidence::Unknown);
    }

    #[test]
    fn scope_list_shape_bounds_count_and_hresult() {
        use ScopeListShape as S;
        // S_OK 空列表是缺失，指针可空可不空。
        assert_eq!(classify_scope_list(0, 0, false), S::Empty);
        assert_eq!(classify_scope_list(0, 0, true), S::Empty);
        // 上限内有数组可读，上限本身可读。
        assert_eq!(classify_scope_list(0, 1, true), S::Values);
        assert_eq!(classify_scope_list(0, MAX_INPUT_SCOPES, true), S::Values);
        // 超上限一律异常：不按宿主报的个数读数组，
        // 哪怕数组非空（个数撒谎时越界读崩宿主）。
        assert_eq!(
            classify_scope_list(0, MAX_INPUT_SCOPES + 1, true),
            S::Failed
        );
        assert_eq!(classify_scope_list(0, u32::MAX, true), S::Failed);
        // 有个数没数组是异常。
        assert_eq!(classify_scope_list(0, 1, false), S::Failed);
        // 非 S_OK 一律异常：失败码、未文档化正码
        // （S_FALSE）都不能当空列表缺失被普通证据盖掉。
        assert_eq!(classify_scope_list(1, 0, false), S::Failed);
        assert_eq!(classify_scope_list(1, 1, true), S::Failed);
        assert_eq!(classify_scope_list(2, 0, false), S::Failed);
        assert_eq!(
            classify_scope_list(0x8000_4005u32 as i32, 0, false),
            S::Failed
        );
        assert_eq!(
            classify_scope_list(0x8000_4005u32 as i32, 1, true),
            S::Failed
        );
    }

    #[test]
    fn composing_never_forces_ordinary() {
        // 组句中不强判：查不到 / 没探针照样未知，只有确知非私密才普通。
        assert_eq!(
            grade_from_probe(Some(None), false, true),
            FieldGrade::Unknown
        );
        assert_eq!(grade_from_probe(None, false, true), FieldGrade::Unknown);
        assert_eq!(
            grade_from_probe(Some(Some(true)), false, true),
            FieldGrade::Private
        );
        assert_eq!(
            grade_from_probe(Some(Some(false)), false, true),
            FieldGrade::Ordinary
        );
    }

    fn refresh_guards() -> ProbeRefreshGuards {
        ProbeRefreshGuards {
            epoch_unchanged: true,
            context_unchanged: true,
            keyboard_disabled_after: Some(false),
            shared_private_after: false,
            request_failed: false,
        }
    }

    #[test]
    fn synchronous_probe_completion_grades_first_press() {
        // B18 首按：请求前没探针，回调在请求返回前同步
        // 落地普通作用域，重读即 Ordinary，不等下一拍。
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), refresh_guards()),
            (FieldGrade::Ordinary, 7)
        );
        // 请求前是查不到作用域的旧结果，同步回调刷新成
        // 普通：认新结果，不沿用陈旧值。
        assert_eq!(
            resolve_probe_refresh(Some((None, 0)), Some((Some(false), 7)), refresh_guards()),
            (FieldGrade::Ordinary, 7)
        );
        // 同步回调查出私密：Private，不放行；共享私密
        // 已置真时哪怕重读是普通也不许盖掉。
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(true), 9)), refresh_guards()).0,
            FieldGrade::Private
        );
        let mut guards = refresh_guards();
        guards.shared_private_after = true;
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), guards).0,
            FieldGrade::Private
        );
        // 复查禁键盘：Private；禁键盘读不到：Unknown。
        let mut guards = refresh_guards();
        guards.keyboard_disabled_after = Some(true);
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), guards).0,
            FieldGrade::Private
        );
        let mut guards = refresh_guards();
        guards.keyboard_disabled_after = None;
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), guards),
            (FieldGrade::Unknown, 0)
        );
    }

    #[test]
    fn pending_or_failed_probe_never_grades_ordinary() {
        // 异步还没回来 / 超时没落地：重读为空，Unknown，
        // 请求前的 None 不构成证据。
        assert_eq!(
            resolve_probe_refresh(None, None, refresh_guards()),
            (FieldGrade::Unknown, 0)
        );
        // 同步回调回来但查不到作用域：Unknown，不是普通。
        assert_eq!(
            resolve_probe_refresh(None, Some((None, 0)), refresh_guards()),
            (FieldGrade::Unknown, 0)
        );
        // 请求失败且请求前没探针：Unknown。
        let mut guards = refresh_guards();
        guards.request_failed = true;
        assert_eq!(
            resolve_probe_refresh(None, None, guards),
            (FieldGrade::Unknown, 0)
        );
        // 请求失败且请求后重读为空：请求前那份普通证据
        // 可能已越过 TTL / 被失效清掉，不回退信任，
        // Unknown（B18：失败时继续信任过期普通是缺陷）。
        assert_eq!(
            resolve_probe_refresh(Some((Some(false), 7)), None, guards),
            (FieldGrade::Unknown, 0)
        );
        assert_eq!(
            resolve_probe_refresh(Some((None, 0)), None, guards),
            (FieldGrade::Unknown, 0)
        );
        // 请求失败但重读仍新鲜且与请求前完全一致：旧
        // 证据此刻仍在 TTL 内、现场未变，只保留不升级。
        assert_eq!(
            resolve_probe_refresh(Some((Some(false), 7)), Some((Some(false), 7)), guards),
            (FieldGrade::Ordinary, 7)
        );
        assert_eq!(
            resolve_probe_refresh(Some((None, 0)), Some((None, 0)), guards),
            (FieldGrade::Unknown, 0)
        );
        // 请求失败期间重读落了不同的新结果：不凭失败
        // 升级成普通，也不沿用旧指纹，Unknown 等下一拍
        // 正常探针确认；唯独重读查出私密照样 Private，
        // 取消信号不降级（请求前私密、重读为空也一样
        // 只降到 Unknown 不放行，见上）。
        assert_eq!(
            resolve_probe_refresh(Some((None, 0)), Some((Some(false), 7)), guards),
            (FieldGrade::Unknown, 0)
        );
        assert_eq!(
            resolve_probe_refresh(Some((Some(false), 7)), Some((Some(false), 8)), guards),
            (FieldGrade::Unknown, 0)
        );
        assert_eq!(
            resolve_probe_refresh(Some((Some(false), 7)), Some((Some(true), 9)), guards),
            (FieldGrade::Private, 9)
        );
        assert_eq!(
            resolve_probe_refresh(Some((Some(true), 9)), None, guards),
            (FieldGrade::Unknown, 0)
        );
        // 续查同步回来把普通刷新成未知：认新结果降级，
        // 不拿请求前的普通盖掉新证据。
        assert_eq!(
            resolve_probe_refresh(Some((Some(false), 7)), Some((None, 0)), refresh_guards()),
            (FieldGrade::Unknown, 0)
        );
    }

    #[test]
    fn probe_refresh_rejected_when_field_changes_mid_request() {
        // 请求中失效纪元变（切字段 / 失焦）：重读到的
        // 普通证据整份不认，字段隔离不为首按让路。
        let mut guards = refresh_guards();
        guards.epoch_unchanged = false;
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), guards),
            (FieldGrade::Unknown, 0)
        );
        // 请求后焦点上下文已不是请求时那个：同样不认。
        let mut guards = refresh_guards();
        guards.context_unchanged = false;
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), guards),
            (FieldGrade::Unknown, 0)
        );
        // 切到私密字段的组合：纪元变 + 共享私密置真，
        // 按 Private 拒绝，不降成 Unknown 含糊过去。
        let mut guards = refresh_guards();
        guards.epoch_unchanged = false;
        guards.shared_private_after = true;
        assert_eq!(
            resolve_probe_refresh(None, Some((Some(false), 7)), guards).0,
            FieldGrade::Private
        );
    }

    #[test]
    fn same_context_different_field_bumps_generation() {
        let mut tracker = FieldTracker::new();
        let first = tracker.observe(identity(100, 7), FieldGrade::Ordinary);
        // 同身份同等级不递增（轮询每拍报同一字段）。
        assert_eq!(
            tracker.observe(identity(100, 7), FieldGrade::Ordinary),
            first
        );
        // 同一 ITfContext、作用域指纹变（换了字段）：代次递增。
        let second = tracker.observe(identity(100, 9), FieldGrade::Ordinary);
        assert!(second > first);
        // 同上下文、视图窗口变：递增。
        let mut moved = identity(100, 9);
        moved.view = 21;
        assert!(tracker.observe(moved, FieldGrade::Ordinary) > second);
        // 等级翻转（普通 -> 未知 / 私密）：递增。
        let unknown = tracker.observe(moved, FieldGrade::Unknown);
        assert!(unknown > second);
        assert!(tracker.observe(moved, FieldGrade::Private) > unknown);
    }

    #[test]
    fn invalidate_bumps_even_when_field_looks_the_same() {
        let mut tracker = FieldTracker::new();
        let before = tracker.observe(identity(100, 7), FieldGrade::Ordinary);
        // 切走再切回同一字段：身份等级都一样，代次也必须变，
        // 旧段的迟到 Final 不能凭旧代次落回来。
        tracker.invalidate();
        assert!(tracker.observe(identity(100, 7), FieldGrade::Ordinary) > before);
    }

    #[test]
    fn late_probe_is_rejected_after_supersede_or_invalidate() {
        let mut gate = ProbeGate::new();
        let (first, epoch) = gate.request(100, 0).expect("first probe");
        // 换上下文的新探针取代旧的，旧结果迟到不许落。
        let (second, _) = gate.request(200, 10).expect("other context");
        assert!(!gate.accept(first, epoch));
        assert!(gate.accept(second, epoch));
        // 字段失效后，在途探针全部作废。
        let (third, epoch) = gate.request(200, 20).expect("after accept");
        gate.invalidate();
        assert!(!gate.accept(third, epoch));
        // 从没发过的序号 0 不认。
        assert!(!gate.accept(0, gate.epoch()));
    }

    #[test]
    fn inflight_probe_is_not_superseded_by_poll_retries() {
        // 组句轮询每 80 ms 续查：同上下文在途探针未落地前，
        // 续查不发新会话、更不取代在途那记，否则异步会话慢过
        // 一拍就永远迟到被丢、等级恒 Unknown（Chrome 唤不起）。
        let mut gate = ProbeGate::new();
        let (sequence, epoch) = gate.request(100, 0).expect("first probe");
        for now_ms in [80, 160, 320, 640] {
            assert_eq!(gate.request(100, now_ms), None);
        }
        // 在途那记在超时窗口内回来，照常落地。
        assert!(gate.accept(sequence, epoch));
        // 落地后下一拍续查立即能发。
        assert!(gate.request(100, 720).is_some());
    }

    #[test]
    fn inflight_probe_times_out_and_abandon_retries() {
        let mut gate = ProbeGate::new();
        let (first, epoch) = gate.request(100, 0).expect("first probe");
        // 超时还没回来：允许重发取代，旧结果迟到不许落。
        let (second, _) = gate
            .request(100, PROBE_INFLIGHT_TIMEOUT_MS)
            .expect("timeout retry");
        assert!(!gate.accept(first, epoch));
        // 会话没受理成：清在途，下一拍立刻重试不等超时。
        gate.abandon(second);
        assert!(gate.request(100, PROBE_INFLIGHT_TIMEOUT_MS + 80).is_some());
        // 失效清在途：新纪元的探针立即能发，旧序号不认。
        let (third, epoch) = gate.request(300, 2_000).expect("other context");
        gate.invalidate();
        assert!(!gate.accept(third, epoch));
        assert!(gate.request(300, 2_080).is_some());
    }
    fn permutations3(items: [RangeEvidence; 3]) -> [[RangeEvidence; 3]; 6] {
        let [a, b, c] = items;
        [
            [a, b, c],
            [a, c, b],
            [b, a, c],
            [b, c, a],
            [c, a, b],
            [c, b, a],
        ]
    }

    #[test]
    fn range_evidence_aggregation_is_order_independent() {
        use ProbeUnknown as U;
        use RangeEvidence as R;
        // 缺失 / 空列表在前不许遮蔽后面的未知值：有普通证据
        // 也一律未知（旧 first_unknown 只记第一个原因，前一
        // 范围缺失会把后一范围 UnknownScopeValue 盖掉误放行）。
        for missing in [
            R::Missing(U::PropertyUnsupported),
            R::Missing(U::NoScopeDeclared),
            R::Missing(U::EmptyScopeList),
        ] {
            for ranges in permutations3([missing, R::UnknownValue, R::Ordinary]) {
                assert_eq!(
                    aggregate_range_evidence(&ranges),
                    (None, Some(U::UnknownScopeValue)),
                    "{ranges:?}"
                );
            }
        }
        // 私密优先：与普通 / 未知值 / 执行异常冲突时都判私密。
        for ranges in permutations3([R::Secret, R::Ordinary, R::UnknownValue]) {
            assert_eq!(aggregate_range_evidence(&ranges), (Some(true), None));
        }
        for ranges in permutations3([
            R::Secret,
            R::Failed(U::PropertyReadFailed),
            R::Missing(U::EmptyScopeList),
        ]) {
            assert_eq!(aggregate_range_evidence(&ranges), (Some(true), None));
        }
        // 普通 + 缺失 = 普通（同一字段只在一处范围声明作用域）。
        for ranges in permutations3([
            R::Ordinary,
            R::Missing(U::NoScopeDeclared),
            R::Missing(U::EmptyScopeList),
        ]) {
            assert_eq!(aggregate_range_evidence(&ranges), (Some(false), None));
        }
        // 普通 + 执行异常 = 未知：异常与缺失分开，出错的范围
        // 可能正是私密声明所在，普通证据不许盖掉它。
        for failed in [
            R::Failed(U::PropertyReadFailed),
            R::Failed(U::ValueNotInputScope),
            R::Failed(U::ScopeListUnavailable),
        ] {
            for ranges in permutations3([R::Ordinary, failed, R::Missing(U::EmptyScopeList)]) {
                let (result, reason) = aggregate_range_evidence(&ranges);
                assert_eq!(result, None, "{ranges:?}");
                assert!(reason.is_some_and(|r| !r.is_missing()), "{ranges:?}");
            }
        }
        // 全缺失 / 全未知值 / 空输入：未知，不是普通。
        assert_eq!(
            aggregate_range_evidence(&[
                R::Missing(U::NoScopeDeclared),
                R::Missing(U::EmptyScopeList),
                R::Missing(U::PropertyUnsupported),
            ])
            .0,
            None
        );
        assert_eq!(
            aggregate_range_evidence(&[R::UnknownValue, R::UnknownValue, R::UnknownValue]),
            (None, Some(U::UnknownScopeValue))
        );
        assert_eq!(aggregate_range_evidence(&[]), (None, None));
        // 单范围与两范围同样成立。
        assert_eq!(
            aggregate_range_evidence(&[R::Ordinary]),
            (Some(false), None)
        );
        assert_eq!(
            aggregate_range_evidence(&[R::Ordinary, R::UnknownValue]).0,
            None
        );
    }

    #[test]
    fn property_acquire_failure_is_not_missing_unless_explicitly_unsupported() {
        // 明确不支持该属性的码是缺失，可被另一来源普通补上。
        for code in [0x8000_4001u32, 0x8000_4002, 0x8004_0503, 0x8004_0204] {
            let reason = classify_property_acquire(code as i32);
            assert_eq!(reason, ProbeUnknown::PropertyUnsupported, "{code:#x}");
            assert!(reason.is_missing(), "{code:#x}");
        }
        // 其余获取失败（E_FAIL、TF_E_DISCONNECTED、TF_E_LOCKED
        // 等）是执行异常，不是缺失。
        for code in [0x8000_4005u32, 0x8004_0504, 0x8004_0500, 0x8007_0005] {
            let reason = classify_property_acquire(code as i32);
            assert_eq!(reason, ProbeUnknown::PropertyAcquireFailed, "{code:#x}");
            assert!(!reason.is_missing(), "{code:#x}");
        }
        // 两来源聚合：普通 + 明确不支持 = 普通；普通 + 获取
        // 异常 = 未知（旧 fallback 普通放行是 fail-open）；
        // 普通 + 私密冲突 = 私密，任意顺序一致。
        use RangeEvidence as R;
        for ranges in permutations3([
            R::Ordinary,
            R::Missing(ProbeUnknown::PropertyUnsupported),
            R::Missing(ProbeUnknown::NoScopeDeclared),
        ]) {
            assert_eq!(aggregate_range_evidence(&ranges), (Some(false), None));
        }
        for ranges in permutations3([
            R::Ordinary,
            R::Failed(ProbeUnknown::PropertyAcquireFailed),
            R::Missing(ProbeUnknown::PropertyUnsupported),
        ]) {
            assert_eq!(
                aggregate_range_evidence(&ranges),
                (None, Some(ProbeUnknown::PropertyAcquireFailed)),
                "{ranges:?}"
            );
        }
        for ranges in permutations3([R::Ordinary, R::Secret, R::Ordinary]) {
            assert_eq!(aggregate_range_evidence(&ranges), (Some(true), None));
        }
    }

    #[test]
    fn property_acquire_raw_s_false_is_missing_only_for_app_property() {
        use ProbeUnknown as U;
        // S_OK + 对象：确已拿到，继续读值（两来源同口径）。
        assert_eq!(classify_property_acquire_raw(0, true, true), None);
        assert_eq!(classify_property_acquire_raw(0, true, false), None);
        // GetAppProperty 文档化 S_FALSE + 空指针 = 属主明确
        // 不支持该属性：缺失，可被另一来源普通补上（B18）。
        let app_unsupported = classify_property_acquire_raw(1, false, true);
        assert_eq!(app_unsupported, Some(U::PropertyUnsupported));
        assert!(app_unsupported.is_some_and(|r| r.is_missing()));
        // GetProperty 没有 S_FALSE 语义：同形状是异常，不缺失。
        assert_eq!(
            classify_property_acquire_raw(1, false, false),
            Some(U::PropertyAcquireFailed)
        );
        // 形状矛盾 / 未文档化正码一律异常：S_OK 没对象、
        // S_FALSE 却给对象、其它正码。
        for (code, has, app) in [
            (0, false, true),
            (0, false, false),
            (1, true, true),
            (1, true, false),
            (2, false, true),
            (2, true, false),
        ] {
            assert_eq!(
                classify_property_acquire_raw(code, has, app),
                Some(U::PropertyAcquireFailed),
                "{code} has={has} app={app}"
            );
        }
        // 失败码没对象：明确不支持码是缺失，一般
        // E_POINTER / E_FAIL 绝不判缺失或普通。
        assert_eq!(
            classify_property_acquire_raw(0x8000_4001u32 as i32, false, true),
            Some(U::PropertyUnsupported)
        );
        for code in [0x8000_4003u32, 0x8000_4005] {
            let reason = classify_property_acquire_raw(code as i32, false, true);
            assert_eq!(reason, Some(U::PropertyAcquireFailed), "{code:#x}");
            assert!(reason.is_some_and(|r| !r.is_missing()), "{code:#x}");
        }
        // 失败码却给对象：形状矛盾，明确不支持码也不算缺失。
        assert_eq!(
            classify_property_acquire_raw(0x8000_4001u32 as i32, true, true),
            Some(U::PropertyAcquireFailed)
        );
        // 聚合回归（B18 Edge 形状）：应用属性明确不支持
        // （缺失）+ 普通属性普通证据 = 普通；私密仍胜；
        // 全缺失仍未知，不凭缺失放行。
        use RangeEvidence as R;
        assert_eq!(
            aggregate_range_evidence(&[R::Missing(U::PropertyUnsupported), R::Ordinary]),
            (Some(false), None)
        );
        assert_eq!(
            aggregate_range_evidence(&[R::Missing(U::PropertyUnsupported), R::Secret]),
            (Some(true), None)
        );
        assert_eq!(
            aggregate_range_evidence(&[
                R::Missing(U::PropertyUnsupported),
                R::Missing(U::NoScopeDeclared),
            ])
            .0,
            None
        );
    }

    #[test]
    fn enumeration_evidence_is_conservative() {
        use ProbeUnknown as U;
        use RangeEvidence as R;
        // 严格空枚举才证实缺失，可被应用属性普通证据补上；
        // 全缺失仍未知，私密仍胜。
        assert!(plain_absent_by_enumeration(true, 0, 0));
        assert_eq!(
            enumeration_evidence(true, 0, &[], 0),
            vec![R::Missing(U::PlainPropertyAbsent)]
        );
        assert_eq!(
            aggregate_range_evidence(&[R::Ordinary, R::Missing(U::PlainPropertyAbsent)]),
            (Some(false), None)
        );
        assert_eq!(
            aggregate_range_evidence(&[
                R::Missing(U::PlainPropertyAbsent),
                R::Missing(U::NoScopeDeclared),
            ])
            .0,
            None
        );
        // 非空枚举无属性身份可核：没找到作用域值、找到
        // 普通、找到空列表都不证实缺失 / 普通，一律未知。
        assert!(!plain_absent_by_enumeration(true, 3, 0));
        assert_eq!(
            enumeration_evidence(true, 3, &[], 0),
            vec![R::Failed(U::PropertyAcquireFailed)]
        );
        assert_eq!(
            enumeration_evidence(true, 3, &[R::Ordinary], 0),
            vec![R::UnknownValue]
        );
        assert_eq!(
            enumeration_evidence(true, 3, &[R::Missing(U::EmptyScopeList)], 0),
            vec![R::UnknownValue]
        );
        // found Ordinary + 未完成 / + 读取失败：未知不被盖掉。
        assert_eq!(
            enumeration_evidence(false, 3, &[R::Ordinary], 0),
            vec![R::UnknownValue, R::Failed(U::PropertyAcquireFailed)]
        );
        assert_eq!(
            enumeration_evidence(true, 3, &[R::Ordinary], 1),
            vec![R::UnknownValue, R::Failed(U::PropertyAcquireFailed)]
        );
        // 空 / 未知值 + 失败：保持未知。
        assert_eq!(
            enumeration_evidence(true, 0, &[], 1),
            vec![R::Failed(U::PropertyAcquireFailed)]
        );
        assert_eq!(
            enumeration_evidence(false, 2, &[R::UnknownValue], 1),
            vec![R::UnknownValue, R::Failed(U::PropertyAcquireFailed)]
        );
        // 已读 Secret 优先：未完成 / 失败不改变私密结论。
        assert_eq!(
            enumeration_evidence(false, 3, &[R::Ordinary, R::Secret], 2),
            vec![R::Secret]
        );
        assert_eq!(
            aggregate_range_evidence(&[R::Ordinary, R::Secret]),
            (Some(true), None)
        );
    }

    #[test]
    fn enum_next_strict_hresult_and_fetched() {
        // 文档口径：取满 S_OK 继续，取不满 S_FALSE 结束。
        assert_eq!(classify_enum_next(0, 16, 16), EnumNext::Continue);
        assert_eq!(classify_enum_next(1, 0, 16), EnumNext::Complete);
        assert_eq!(classify_enum_next(1, 3, 16), EnumNext::Complete);
        // 异常 HRESULT / fetched 一律失败，不算走完。
        assert_eq!(classify_enum_next(0, 3, 16), EnumNext::Failed);
        assert_eq!(classify_enum_next(0, 0, 16), EnumNext::Failed);
        assert_eq!(classify_enum_next(1, 16, 16), EnumNext::Failed);
        assert_eq!(classify_enum_next(2, 0, 16), EnumNext::Failed);
        assert_eq!(classify_enum_next(-2147467259, 0, 16), EnumNext::Failed);
        assert_eq!(classify_enum_next(0, 17, 16), EnumNext::Failed);
        assert_eq!(classify_enum_next(1, 17, 16), EnumNext::Failed);
    }

    #[test]
    fn keyboard_flags_known_true_wins_over_read_failure() {
        // 任一确知禁用即禁用：另一项读不到不许把已知禁用
        // 丢成未知 / 没禁（旧两个 `?` 会整份变 None，再被
        // unwrap_or(false) 变成不透传，密码框里组句）。
        assert_eq!(aggregate_keyboard_flags(Some(true), None), Some(true));
        assert_eq!(aggregate_keyboard_flags(None, Some(true)), Some(true));
        assert_eq!(
            aggregate_keyboard_flags(Some(true), Some(false)),
            Some(true)
        );
        // 两者确知没禁才确知没禁。
        assert_eq!(
            aggregate_keyboard_flags(Some(false), Some(false)),
            Some(false)
        );
        // 一假一读不到 / 都读不到：未知，不当没禁。
        assert_eq!(aggregate_keyboard_flags(Some(false), None), None);
        assert_eq!(aggregate_keyboard_flags(None, Some(false)), None);
        assert_eq!(aggregate_keyboard_flags(None, None), None);
    }
}
