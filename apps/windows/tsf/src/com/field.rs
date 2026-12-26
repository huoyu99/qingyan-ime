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

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
}

/// 私密探针的序号门：只认最后一次请求的探针结果。
/// 旧探针迟到（请求后字段已换、或已被更新的探针取代）直接丢弃，
/// 不许它把新字段的私密判定改回旧值、也不许它误报 Privacy
/// 掐掉新字段的录音。失效纪元变化同样让在途探针作废。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeGate {
    latest: u64,
    epoch: u64,
}

impl ProbeGate {
    pub(crate) const fn new() -> Self {
        Self {
            latest: 0,
            epoch: 0,
        }
    }

    /// 发起一次探针，返回它的序号（从 1 起，0 = 从没发过）。
    pub(crate) fn request(&mut self) -> u64 {
        self.latest = self.latest.wrapping_add(1).max(1);
        self.latest
    }

    /// 这记探针结果还能不能落：序号必须是最新、且请求后没失效过。
    pub(crate) fn accept(&self, sequence: u64, epoch_at_request: u64) -> bool {
        sequence != 0 && sequence == self.latest && epoch_at_request == self.epoch
    }

    pub(crate) fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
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
pub(crate) fn probe_request() -> (u64, u64) {
    PROBE_GATE.with(|slot| {
        let mut gate = slot.get();
        let sequence = gate.request();
        let epoch = gate.epoch();
        slot.set(gate);
        (sequence, epoch)
    })
}

/// 迟到探针过门检查：被取代 / 已失效的探针结果不许落。
pub(crate) fn probe_accept(sequence: u64, epoch_at_request: u64) -> bool {
    PROBE_GATE.with(|slot| slot.get().accept(sequence, epoch_at_request))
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
        let first = gate.request();
        let epoch = gate.epoch();
        assert!(gate.accept(first, epoch));
        // 更新的探针发出后，旧探针迟到结果不许落。
        let second = gate.request();
        assert!(!gate.accept(first, epoch));
        assert!(gate.accept(second, epoch));
        // 字段失效后，在途探针全部作废。
        gate.invalidate();
        assert!(!gate.accept(second, epoch));
        // 从没发过的序号 0 不认。
        assert!(!gate.accept(0, gate.epoch()));
    }
}
