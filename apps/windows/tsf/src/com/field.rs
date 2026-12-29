//! 字段身份、代次与私密探针的纯判定（不碰 COM，单测直接测）。
//!
//! 三级判定的底线：只有探针**确知**输入作用域非私密（`Some(false)`）
//! 才算 `Ordinary`。查不到作用域（`Some(None)`，记事本等不支持
//! `GUID_PROP_INPUTSCOPE` 的应用）、探针没回来（`None`）、组句中
//! ——都不构成「普通字段」的证据，一律 `Unknown` 不放行。旧逻辑把
//! `Some((None, _))` 与组句中都强判 `Ordinary`，是 fail-open。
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

/// 探针查不到作用域的原因：只进日志帮真机定位是哪一步断的，
/// 定级一律 `Unknown`，原因不同不改变放行结论。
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
    /// 作用域列表为空：宿主没声明任何作用域，不是普通证据。
    EmptyScopeList,
    /// 作用域含未知 / 未来值：无法确知非私密，不放行。
    UnknownScopeValue,
}

impl ProbeUnknown {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::NoSelection => "no-selection",
            Self::PropertyUnavailable => "property-unavailable",
            Self::ValueNotInputScope => "value-not-input-scope",
            Self::ScopeListUnavailable => "scope-list-unavailable",
            Self::EmptyScopeList => "empty-scope-list",
            Self::UnknownScopeValue => "unknown-scope-value",
        }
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
