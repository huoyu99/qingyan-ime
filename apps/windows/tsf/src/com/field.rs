//! 字段身份、代次与私密探针的纯判定（不碰 COM，单测直接测）。
//!
//! 三级判定的底线：探针**确知**输入作用域非私密（`Some(false)`）
//! 算 `Ordinary`；探针没回来（`None`）、组句中本身都不构成
//! 「普通字段」的证据，一律 `Unknown` 不放行。旧逻辑把
//! `Some((None, _))` 与组句中都强判 `Ordinary`，是 fail-open。
//!
//! 查不到作用域（`Some(None)`，记事本等不支持
//! `GUID_PROP_INPUTSCOPE` 的普通宿主）单独一条证据链
//! （[`ScopeLessEvidence`]）：选区在、同一上下文连续两次新鲜探针
//! 都稳定查不到作用域、键盘确知未禁用（非密码框 / 非空上下文）、
//! 文档确知可写、视图窗口在——五项全齐才 `Ordinary`。这不是
//! 放行 `Unknown`、更不是宿主白名单：任一项缺失仍 `Unknown`；
//! 已知私密作用域 / 禁键盘仍 `Private`，优先级不变。
//!
//! 字段身份不只认 `ITfContext` 裸指针：同一上下文在浏览器 / Electron
//! 里会被不同字段复用。身份 = 文档管理器 + 上下文 + 视图窗口 +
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

/// 作用域缺失时确认「普通可编辑字段」的证据（B18/B01 记事本）。
///
/// 记事本这类普通宿主不声明 `GUID_PROP_INPUTSCOPE`，探针恒
/// `Some(None)`；只认作用域等于语音在普通宿主里永远不可用。
/// 替代证据必须全齐，缺一仍 `Unknown`：
/// - 探针拿到了选区、只是作用域查不到（[`ProbeUnknown::scope_less`]
///   为真；没选区说明可能不在输入字段里，永不算）；
/// - 同一上下文连续 [`SCOPE_LESS_MIN_STREAK`] 次新鲜探针同因
///   查不到：一次查不到可能是探针查错上下文的瞬时结果，
///   稳定查不到才是宿主不声明作用域；
/// - 键盘确知未禁用：`KEYBOARD_DISABLED` / `EMPTYCONTEXT`
///   两个 compartment 都读得到且为零（密码框 / 空上下文走
///   这条，读不到按证据缺失，不按未禁用猜）；
/// - 文档确知可写：`GetStatus` 成功且无只读 / 加载中标志；
/// - 视图窗口在：字段有真实落点，不是无窗口的残留上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScopeLessEvidence {
    /// 查不到作用域的原因（没选区永不算证据）。
    pub(crate) unknown: ProbeUnknown,
    /// 同一上下文连续同因查不到作用域的新鲜探针次数。
    pub(crate) streak: u32,
    /// 键盘确知未禁用（两 compartment 读得到且为零）。
    pub(crate) keyboard_enabled_known: bool,
    /// 文档确知可写（`GetStatus` 成功且非只读 / 加载中）。
    pub(crate) document_writable: bool,
    /// 视图窗口句柄量得到。
    pub(crate) has_view: bool,
}

/// 作用域缺失证据要求的最少连续探针次数。探针新鲜期 700 ms、
/// 过 300 ms 续查，连续两次约在一个同步周期内凑齐；焦点刚切
/// 进记事本立刻按热键可能还差一记，下一拍起可用。
pub(crate) const SCOPE_LESS_MIN_STREAK: u32 = 2;

impl ScopeLessEvidence {
    /// 五项证据是否全齐。
    pub(crate) fn complete(self) -> bool {
        self.unknown.scope_less()
            && self.streak >= SCOPE_LESS_MIN_STREAK
            && self.keyboard_enabled_known
            && self.document_writable
            && self.has_view
    }
}

/// 按探针结果定级。`probe` 外层 `None` = 没查过 / 已过期，
/// 是未知；内层 `None` = 查过但查不到作用域，只有
/// `scope_less` 证据全齐才普通（见 [`ScopeLessEvidence`]）。
/// `composing` 只作记录：组句中不豁免、不强判，判定与非组句一致。
/// 私密判据优先级不变：禁键盘 / 私密作用域先于一切证据。
pub(crate) fn grade_from_probe(
    probe: Option<Option<bool>>,
    keyboard_disabled: bool,
    composing: bool,
    scope_less: Option<ScopeLessEvidence>,
) -> FieldGrade {
    let _ = composing;
    if keyboard_disabled {
        return FieldGrade::Private;
    }
    match probe {
        Some(Some(true)) => FieldGrade::Private,
        Some(Some(false)) => FieldGrade::Ordinary,
        Some(None) if scope_less.is_some_and(ScopeLessEvidence::complete) => FieldGrade::Ordinary,
        Some(None) | None => FieldGrade::Unknown,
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

/// 探针查不到作用域的原因：进日志帮真机定位是哪一步断的，
/// 也决定能不能进作用域缺失证据链（[`Self::scope_less`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeUnknown {
    /// 选区拿不到（顶层上下文选区在子上下文、空上下文等）。
    NoSelection,
    /// `GUID_PROP_INPUTSCOPE` 属性本身拿不到 / 读值失败。
    PropertyUnavailable,
    /// 属性值不是 `ITfInputScope`（含 `VT_EMPTY`：该范围没设作用域）。
    ValueNotInputScope,
    /// `GetInputScopes` 失败或返回空数组。
    ScopeListUnavailable,
}

impl ProbeUnknown {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NoSelection => "no-selection",
            Self::PropertyUnavailable => "property-unavailable",
            Self::ValueNotInputScope => "value-not-input-scope",
            Self::ScopeListUnavailable => "scope-list-unavailable",
        }
    }

    /// 是不是「选区在、宿主不声明作用域」：探针已拿到当前字段
    /// 的选区范围，只是作用域属性 / 值 / 列表拿不到。这类才进
    /// [`ScopeLessEvidence`]；没选区可能根本不在输入字段里
    /// （顶层上下文、空上下文、桌面残留），永不算证据。
    pub(crate) fn scope_less(self) -> bool {
        !matches!(self, Self::NoSelection)
    }
}

/// 连续同因查不到作用域的计数：`previous` 是上一记探针的
/// `(上下文裸指针, 原因, 连续次数)`，`unknown` 是这一记的
/// 原因（`None` = 这一记查到了作用域）。换上下文、换原因、
/// 查到作用域都从头计；同上下文同因才累加。失效清缓存时
/// 调用方把 `previous` 一并清掉，计数不跨字段继承。
pub(crate) fn next_unknown_streak(
    previous: Option<(isize, ProbeUnknown, u32)>,
    context: isize,
    unknown: Option<ProbeUnknown>,
) -> u32 {
    let Some(reason) = unknown else {
        return 0;
    };
    match previous {
        Some((previous_context, previous_reason, streak))
            if previous_context == context && previous_reason == reason =>
        {
            streak.saturating_add(1)
        }
        _ => 1,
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

    /// 证据全齐的作用域缺失证据（记事本稳定查不到作用域的样子）。
    fn scope_less_complete() -> ScopeLessEvidence {
        ScopeLessEvidence {
            unknown: ProbeUnknown::ValueNotInputScope,
            streak: SCOPE_LESS_MIN_STREAK,
            keyboard_enabled_known: true,
            document_writable: true,
            has_view: true,
        }
    }

    #[test]
    fn only_confirmed_non_secret_scope_is_ordinary() {
        // 确知非私密作用域才普通；私密作用域 / 禁键盘是私密。
        assert_eq!(
            grade_from_probe(Some(Some(false)), false, false, None),
            FieldGrade::Ordinary
        );
        assert_eq!(
            grade_from_probe(Some(Some(true)), false, false, None),
            FieldGrade::Private
        );
        assert_eq!(
            grade_from_probe(Some(Some(false)), true, false, None),
            FieldGrade::Private
        );
        // 查不到作用域（Some(None)）无证据是未知，不是普通（旧 fail-open）。
        assert_eq!(
            grade_from_probe(Some(None), false, false, None),
            FieldGrade::Unknown
        );
        // 探针没回来同样未知，证据再全也不算（证据必须来自新鲜探针）。
        assert_eq!(
            grade_from_probe(None, false, false, Some(scope_less_complete())),
            FieldGrade::Unknown
        );
    }

    #[test]
    fn composing_never_forces_ordinary() {
        // 组句中不强判：查不到无证据 / 没探针照样未知。
        assert_eq!(
            grade_from_probe(Some(None), false, true, None),
            FieldGrade::Unknown
        );
        assert_eq!(
            grade_from_probe(None, false, true, None),
            FieldGrade::Unknown
        );
        assert_eq!(
            grade_from_probe(Some(Some(true)), false, true, None),
            FieldGrade::Private
        );
        assert_eq!(
            grade_from_probe(Some(Some(false)), false, true, None),
            FieldGrade::Ordinary
        );
        // 组句中证据全齐与非组句同判：组句既不豁免也不额外阻断。
        assert_eq!(
            grade_from_probe(Some(None), false, true, Some(scope_less_complete())),
            FieldGrade::Ordinary
        );
    }

    #[test]
    fn scope_less_host_is_ordinary_only_with_complete_evidence() {
        // 记事本：选区在、连续两次同因查不到作用域、键盘确知未禁用、
        // 文档可写、视图在——五项全齐才普通，双触发才可用。
        for unknown in [
            ProbeUnknown::PropertyUnavailable,
            ProbeUnknown::ValueNotInputScope,
            ProbeUnknown::ScopeListUnavailable,
        ] {
            let evidence = ScopeLessEvidence {
                unknown,
                ..scope_less_complete()
            };
            assert_eq!(
                grade_from_probe(Some(None), false, false, Some(evidence)),
                FieldGrade::Ordinary,
                "{unknown:?}"
            );
        }
        // 任一项缺失仍未知：不放行 Unknown。
        let incomplete = [
            // 没选区永不算证据（可能不在输入字段里）。
            ScopeLessEvidence {
                unknown: ProbeUnknown::NoSelection,
                ..scope_less_complete()
            },
            // 只查到一次：可能是探针查错上下文的瞬时结果。
            ScopeLessEvidence {
                streak: SCOPE_LESS_MIN_STREAK - 1,
                ..scope_less_complete()
            },
            // 键盘状态读不到：不能按未禁用猜（密码框走禁键盘）。
            ScopeLessEvidence {
                keyboard_enabled_known: false,
                ..scope_less_complete()
            },
            // 只读 / 加载中 / 状态读不到：不是可上屏的普通字段。
            ScopeLessEvidence {
                document_writable: false,
                ..scope_less_complete()
            },
            // 无视图窗口：残留上下文没有真实落点。
            ScopeLessEvidence {
                has_view: false,
                ..scope_less_complete()
            },
        ];
        for evidence in incomplete {
            assert_eq!(
                grade_from_probe(Some(None), false, false, Some(evidence)),
                FieldGrade::Unknown,
                "{evidence:?}"
            );
        }
    }

    #[test]
    fn private_verdicts_override_scope_less_evidence() {
        // 私密底线不变：证据全齐也压不过禁键盘 / 私密作用域。
        assert_eq!(
            grade_from_probe(Some(None), true, false, Some(scope_less_complete())),
            FieldGrade::Private
        );
        assert_eq!(
            grade_from_probe(Some(Some(true)), false, false, Some(scope_less_complete())),
            FieldGrade::Private
        );
    }

    #[test]
    fn unknown_streak_resets_on_context_reason_or_known_scope() {
        let reason = ProbeUnknown::ValueNotInputScope;
        // 同上下文同因累加，凑满最少次数。
        assert_eq!(next_unknown_streak(None, 100, Some(reason)), 1);
        assert_eq!(
            next_unknown_streak(Some((100, reason, 1)), 100, Some(reason)),
            2
        );
        // 换上下文 / 换原因从头计，旧字段的计数不继承。
        assert_eq!(
            next_unknown_streak(Some((100, reason, 5)), 200, Some(reason)),
            1
        );
        assert_eq!(
            next_unknown_streak(
                Some((100, reason, 5)),
                100,
                Some(ProbeUnknown::PropertyUnavailable)
            ),
            1
        );
        // 查到作用域（普通或私密）清零。
        assert_eq!(next_unknown_streak(Some((100, reason, 5)), 100, None), 0);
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
}
