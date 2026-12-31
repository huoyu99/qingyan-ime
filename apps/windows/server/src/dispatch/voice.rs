//! Router 的语音接入：触发键按下 / 抬起、最终文本上屏、配置装配。
//!
//! 状态机本体在 [`crate::voice`]；这里管它与会话 / 组句 / Engine 的关系：
//! 私密会话不触发，组句中触发先把拼音原样落定（接在语音文本前面一起交回），
//! 最终文本经 `Engine::commit_voice` 记历史后挂到 `clicked` 同一条待上屏通道，
//! DLL 下一拍 `Poll` 取走。模型缺失等不可用原因记进状态（设置页下一批读）。
//!
//! 提示浮窗复用候选窗口通道：合成一帧只有 preedit 行的深色横排 [`Frame`]
//! （「🎙 请开始说话」/ Partial /「识别中…」）经 `CandidateSink::show` 摆到
//! 触发时光标矩形下方，不新开窗口类型；上屏 / 出错 / 作废后收起。键盘触发时
//! DLL 先报退路锚点开录音、再补发一记带光标矩形的按下贴准锚点，已在语音中的
//! 会话只更新锚点不重复开录音（免得组句前缀重复交回）。
//!
//! 右键长按走 Server 自己的鼠标钩子（[`crate::voice::mouse_hook`]）：门控
//! （青简是当前输入法、模式会话在、非私密、`[voice]` 开且 `mouse_trigger` 开）
//! 在处理消息与 tick 后同步给钩子，触发事件在 `advance_voice` 里取走，
//! 与键盘触发汇到同一条 `handle_voice_key`。

use std::time::{Duration, Instant};

use qingjian_platform::protocol::{Frame, PreeditKind, PreeditSegment, ScreenRect, SessionId};
use qingjian_platform::{Appearance, LayoutMode, UserDirs, VoiceConfig};

use super::Router;
use crate::voice::{MouseVoice, VoiceOutcome, build_transcriber, unavailable_reason};

/// 开录要求的可编辑真值新鲜期：按下那一刻，DLL 最近一次 `SyncMode`
/// 报真值必须在 500 ms 内（前台每 320 ms 报一次，正常总在窗内）。
/// 超过它没再报（切到桌面 / 非输入区后停报）门控就关、按下不接管；
/// 旧的 2.5 秒窗会让停报后两秒内的长按在无输入框处开录音。
const EDITABLE_PRESS_FRESH: Duration = Duration::from_millis(500);

/// 语音最终文本挂到待上屏通道后多久没被取走就作废：正常 Poll
/// 80 ms 一拍就取走，2 秒还没取走说明 DLL 已停轮询 / 焦点已走，
/// 文本绝不留着延迟落进下一个输入框。
pub(super) const VOICE_PENDING_TTL: Duration = Duration::from_millis(2_000);

/// 语音浮窗强制重摆间隔：候选窗可能被别处收掉 / 画失败而记录还以为显示着，
/// 语音进行中每隔它重摆一次，浮窗不会刚开始说话就消失不见。
/// 3 秒够兜底，又不像 1 秒那样频繁重画抢候选窗。
const PROMPT_RESHOW: Duration = Duration::from_millis(3_000);

/// 右键触发后等光标锚点补发的最长等待：DLL 收到 `voice_active` 跳变后
/// 量光标再补发，正常约 370 ms 到。等待期内浮窗先不摆（yu 裁决方案 1），
/// 免得先贴鼠标再跳光标；超时还没到就用鼠标位置兜底显示，别让用户
/// 对着没提示的录音说话。键盘触发锚点随按下就来，不走这条等待。
const PROMPT_ANCHOR_WAIT: Duration = Duration::from_millis(600);

/// Finishing 期间记下的再触发最长保留多久：交付后开新段靠它，
/// 但按下证据不能无限期延寿——收尾异常拖过这个时长，用户多半
/// 已松开 / 切走，旧按下作废，松开重按即可。长录音收尾解码
/// 正常远短于它。
const RETRIGGER_MAX_AGE: Duration = Duration::from_secs(30);

/// 这一段语音是哪条路触发的：键盘与右键同时按住时，先开始的那条说了算，
/// 另一条的按下 / 松开都忽略，免得右键松开把键盘录着的一段掐掉（反之亦然）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VoiceTrigger {
    Keyboard,
    Mouse,
}

/// 语音门控眼里这个会话当前字段的等级：只有 [`FieldClass::Ordinary`]
/// 能开录音、能接最终文本；私密与无法确认（未知）一律不放行。
/// 双触发（键盘 / 右键）与交付守卫共用这一份分级，不各判一套。
///
/// `Ordinary` 的证据链：DLL 探针确知输入作用域非私密才报
/// `FieldGrade::Ordinary`（查不到作用域、组句中都报未知），
/// 服务端再叠新鲜期 / 迟滞 / 排除宿主 / 私密标记复核。
/// 任一环不成立都是私密或未知，不放行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FieldClass {
    /// 普通可编辑：可编辑真值新鲜（或交付时标记未被显式清掉）、非私密。
    Ordinary,

    /// 私密：DLL 报了私密（密码 / PIN / 无痕类作用域），禁止采集与交付。
    Private,

    /// 未知：无法确认是普通可编辑字段，禁止采集与交付。
    Unknown,
}

/// 按会话信息给当前字段分级（纯判定，状态机测试直接测它）。
///
/// `fresh` 是开录要求的可编辑真值新鲜期；`None` 是交付 / 再触发
/// 判定——语音期间 DLL 走 `Poll` 不发 `SyncMode`，上报时刻必然变旧，
/// 那时只认「标记没被显式清掉」，新鲜期由待上屏时效与显式失焦 /
/// 私密翻转清标记兜底。
///
/// 组句中与语音进行中豁免新鲜期（组句 / 录音本身证明在字段里），
/// 但不豁免其余判据：从没确认过可编辑（`editable` 为 `None`）、
/// 私密、排除宿主、连续两记假值，组句中照样是私密 / 未知。
/// 单记假值仍按探针抖动迟滞（真机日志：Muse / Chrome / ChatGPT
/// 里真假交替上百次，桌面另有指针目标校验兜底），连续两记清
/// 标记后即未知；这一拍迟滞是已知残留窗口，收紧要等 DLL 分级
/// 上报后按字段身份判，不能靠服务端猜抖动还是切字段。
/// `field_class` 拒绝的精确原因（B18 诊断）：冷点击无
/// notice 时分清是等级落后、代次 / 新鲜期、还是模式
/// 会话没跟上，不再只记「未知」。只进日志与测试，
/// 不改变判定口径：任一原因都 fail-closed。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FieldReject {
    NoSession,
    PrivateFlag,
    PrivateGrade,
    UnknownGrade,
    ExcludedHost,
    FalseStreak,
    NeverEditable,
    StaleEditable,
}

impl FieldReject {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NoSession => "no-session",
            Self::PrivateFlag => "private-flag",
            Self::PrivateGrade => "private-grade",
            Self::UnknownGrade => "unknown-grade",
            Self::ExcludedHost => "excluded-host",
            Self::FalseStreak => "editable-false-streak",
            Self::NeverEditable => "never-editable",
            Self::StaleEditable => "stale-editable",
        }
    }
}

fn classify_field(
    info: Option<&super::session::SessionInfo>,
    fresh: Option<Duration>,
    composing_here: bool,
    voice_active_here: bool,
) -> FieldClass {
    classify_field_reason(info, fresh, composing_here, voice_active_here).0
}

fn classify_field_reason(
    info: Option<&super::session::SessionInfo>,
    fresh: Option<Duration>,
    composing_here: bool,
    voice_active_here: bool,
) -> (FieldClass, Option<FieldReject>) {
    let Some(info) = info else {
        return (FieldClass::Unknown, Some(FieldReject::NoSession));
    };
    if info.private {
        return (FieldClass::Private, Some(FieldReject::PrivateFlag));
    }
    if info.grade == qingjian_platform::protocol::FieldGrade::Private {
        return (FieldClass::Private, Some(FieldReject::PrivateGrade));
    }
    if info.grade != qingjian_platform::protocol::FieldGrade::Ordinary {
        return (FieldClass::Unknown, Some(FieldReject::UnknownGrade));
    }
    if app_excluded_from_voice(info.app.as_deref()) {
        return (FieldClass::Unknown, Some(FieldReject::ExcludedHost));
    }
    if info.editable_false_streak > 1 {
        return (FieldClass::Unknown, Some(FieldReject::FalseStreak));
    }
    let Some(at) = info.editable else {
        return (FieldClass::Unknown, Some(FieldReject::NeverEditable));
    };
    let fresh_enough = match fresh {
        None => true,
        Some(window) => at.elapsed() <= window || composing_here || voice_active_here,
    };
    if fresh_enough {
        (FieldClass::Ordinary, None)
    } else {
        (FieldClass::Unknown, Some(FieldReject::StaleEditable))
    }
}

/// 原子落报能不能认（v15 安全回归）：代次 0 永不认；
/// 代次倒退（迟到 / 重复旧报）不认，绝不拿旧普通盖掉
/// 已存的更新私密 / 未知；同代次只认同级或降级
/// （普通→未知 / 私密、未知→私密），同代次升级
/// （未知 / 私密→普通、私密→未知）是证据冲突，不认；
/// 代次前进（真换字段）或首报（已存 0）认。拒绝时
/// 调用方整份不落、不刷新可编辑真值、且禁止本次触发，
/// 不能沿已存新鲜普通开录。
fn atomic_report_accepted(
    prev_grade: qingjian_platform::protocol::FieldGrade,
    prev_generation: u64,
    grade: qingjian_platform::protocol::FieldGrade,
    generation: u64,
) -> bool {
    use qingjian_platform::protocol::FieldGrade;
    if generation == 0 {
        return false;
    }
    if prev_generation == 0 || generation > prev_generation {
        return true;
    }
    if generation < prev_generation {
        return false;
    }
    // 同代次：同级重复认；降级（更保守）认；升级不认。
    matches!(
        (prev_grade, grade),
        (FieldGrade::Ordinary, _)
            | (
                FieldGrade::Unknown,
                FieldGrade::Unknown | FieldGrade::Private
            )
            | (FieldGrade::Private, FieldGrade::Private)
    )
}

/// 原因提示浮窗显示多久：与既有三处提示一致（模型缺失 /
/// 没开始成 / 异步失败），本批只绑会话代次、不改时长。
const VOICE_NOTICE_TTL: Duration = Duration::from_secs(3);

/// 前台是不是已切离触发时的应用：查不到前台（0）不误判，
/// 本进程窗口（状态条菜单）不算切走。
fn foreground_left(start_pid: u32, now_pid: u32, own_pid: u32) -> bool {
    start_pid != 0 && now_pid != 0 && now_pid != start_pid && now_pid != own_pid
}

impl Router {
    /// 按 `[voice]` 装配 / 重构造识别方（启动时 main 调、热加载配置变了调，
    /// 仿 `attach_cloud`）。正在进行的一段先作废。右键长按钩子同在这里启停：
    /// 总开关或 `mouse_trigger` 关着就不装（已装的卸载，右键完全恢复原样）。
    pub fn configure_voice(&mut self, config: &VoiceConfig, user: Option<&UserDirs>) {
        // 与上次真正装配的配置及用户目录都没变：早退，不重构造
        // 识别方、不卸装钩子、不作废正在进行的一段（热加载每秒看
        // 配置，无关字段变化不该把录音掐掉）。首次装配 applied_voice
        // 为 None，不早退。
        if self.applied_voice.as_ref() == Some(config) && self.voice_user_dirs.as_ref() == user {
            return;
        }
        self.applied_voice = Some(config.clone());
        self.config.voice = config.clone();
        self.mouse_hook
            .set_enabled(config.enabled && config.mouse_trigger);
        self.voice.set_transcriber(build_transcriber(config, user));
        self.voice_trigger = None;
        self.voice_retrigger = None;
        // 正在进行的一段已作废：组句前缀守卫过就交回（用户已敲的拼音别丢），
        // 不过就丢，别留给下一段误拼。排队的旧鼠标事件一并排空，
        // 免得新配置下旧 Down 开一段新录音。
        if let Some((owner, _)) = self.voice_prefix.as_ref().map(|(o, t)| (*o, t.clone())) {
            let prefix = self.take_voice_prefix(owner);
            if !prefix.is_empty() && self.voice_delivery_allowed(owner) {
                self.deliver_voice_text(owner, prefix);
            }
        }
        let _ = self.mouse_hook.drain();
        // 配置已换：旧配置下的原因提示一并清，别摆到新状态上。
        self.voice_notice = None;
        self.refresh_voice_prompt();
        self.voice_user_dirs = user.cloned();
        self.sync_mouse_gate();
    }

    /// 置原因提示，绑定原会话与此刻字段代次：之后切私密 /
    /// 未知 / 新代次 / 其他应用、失焦，提示立刻作废
    /// （见 [`Self::voice_notice_current`] 与各清除路径），
    /// 不把旧字段的原因摆到新字段上。
    fn set_voice_notice(&mut self, session: SessionId, text: String) {
        let generation = self
            .sessions
            .get(&session)
            .map_or(0, |info| info.generation);
        self.voice_notice = Some((session, generation, text, Instant::now() + VOICE_NOTICE_TTL));
    }

    /// 原因提示现在还成立吗：没过期、原会话还在、字段代次
    /// 没变、当前字段仍确知普通、青简仍在原会话前台。
    /// 任一不成立返回 `None`，调用方清掉不显示。
    fn voice_notice_current(&self) -> Option<&str> {
        let (owner, generation, text, until) = self.voice_notice.as_ref()?;
        let current = Instant::now() < *until
            && self.ime_active
            && self.mode_session == Some(*owner)
            && self
                .sessions
                .get(owner)
                .is_some_and(|info| info.generation == *generation)
            && self.field_class(*owner, None) == FieldClass::Ordinary;
        current.then_some(text.as_str())
    }

    /// 清掉这个会话的原因提示（失焦 / 私密 / 会话关闭时调）；
    /// 别的会话的提示不动。浮窗收起由调用方的刷新负责。
    fn clear_voice_notice_for(&mut self, session: SessionId) {
        if self
            .voice_notice
            .as_ref()
            .is_some_and(|(owner, _, _, _)| *owner == session)
        {
            self.voice_notice = None;
        }
    }

    /// 提示已过期或绑定失效就当场清并收浮窗：每条消息处理
    /// 后与每拍推进时调，切字段 / 切应用不靠过期兜底。
    /// 提示仍成立时什么都不做，不扰动锚点等待。
    pub(super) fn prune_voice_notice(&mut self) {
        if self.voice_notice.is_some() && self.voice_notice_current().is_none() {
            tracing::debug!("语音原因提示绑定失效，清除");
            self.voice_notice = None;
            if !self.voice.is_active() {
                self.voice_mouse_foreground_pid = None;
            }
            self.refresh_voice_prompt();
        }
    }

    /// 把右键长按门控同步给鼠标钩子：青简是当前输入法、模式会话还在、
    /// 不在私密框、`[voice]` 总开关与 `mouse_trigger` 都开着，才接管右键长按，
    /// 目标会话就是模式会话。处理消息与 tick 后调，状态一变门控立刻跟上；
    /// 按下途中门控关了，钩子那边会把那一记恢复原样 / 发松开收尾。
    pub(super) fn sync_mouse_gate(&mut self) {
        self.voice.recover_if_idle();
        // 键盘触发的语音进行中关鼠标门控：右键照常出菜单，别被钩子吞了
        // 又被来源仲裁忽略。右键自己触发的一段不能关，关了钩子发 Up 掐段。
        let session = if self.voice_trigger == Some(VoiceTrigger::Keyboard) {
            None
        } else {
            self.mode_session
                .filter(|session| self.mouse_gate_eligible(*session))
        };
        self.mouse_hook.sync_gate(session);
    }

    /// 右键长按这一刻能不能归这个会话：青简是当前输入法、模式会话就是它、
    /// 非私密、配置开着，且 DLL 最近刚报过「光标在可编辑输入框里」。
    /// `mode_session` / `ime_active` 只说明青简在前台、会话还残留，
    /// 桌面空白与网页非输入区同样满足，绝不能单独拿它们放行录音。
    fn mouse_gate_eligible(&self, session: SessionId) -> bool {
        self.mouse_gate_eligible_within(session, EDITABLE_PRESS_FRESH)
    }

    /// 长按到点开录前的复核：真值在「按下前 500 ms 内」报过才算。
    /// 按下到触发隔着长按阈值（350 ms），拿触发时刻的年龄判会误杀
    /// 正常长按，所以用按下距今时长把年龄折回按下那一刻。
    fn mouse_down_eligible(&self, session: SessionId, pressed_ago: Duration) -> bool {
        self.mouse_gate_eligible_within(session, EDITABLE_PRESS_FRESH + pressed_ago)
    }

    /// 这个会话当前字段的等级（见 [`classify_field`]）：组句 / 语音
    /// 进行中豁免新鲜期，其余判据不豁免。焦点真丢失时 `editable`
    /// 被显式清掉（SyncMode 连续假值 / Commit / 私密翻转），
    /// 这里随即变未知，门控与交付立刻关。
    fn field_class(&self, session: SessionId, fresh: Option<Duration>) -> FieldClass {
        classify_field(
            self.sessions.get(&session),
            fresh,
            self.focused == Some(session) && self.composing(),
            self.voice.is_active_for(session),
        )
    }

    fn field_class_reason(
        &self,
        session: SessionId,
        fresh: Option<Duration>,
    ) -> (FieldClass, Option<FieldReject>) {
        classify_field_reason(
            self.sessions.get(&session),
            fresh,
            self.focused == Some(session) && self.composing(),
            self.voice.is_active_for(session),
        )
    }

    fn mouse_gate_eligible_within(&self, session: SessionId, fresh: Duration) -> bool {
        self.mode_session == Some(session)
            && self.ime_active
            && self.config.voice.enabled
            && self.config.voice.mouse_trigger
            // 识别方不可用（模型没下载等）不接管右键：长按照常出菜单，
            // 别吞了菜单又零反馈（默认配置模型未下载正是这个状态）。
            && self.voice.available()
            // 只有普通可编辑字段接管右键：私密与未知（没确认过 /
            // 过期 / 连续假值 / 排除宿主）都照常出菜单不开录音。
            // 单记假值的探针抖动迟滞在分级里（见 classify_field）。
            && self.field_class(session, Some(fresh)) == FieldClass::Ordinary
    }

    /// 记下 DLL 报的可编辑焦点，返回迟滞后的有效值：真值刷新时刻并
    /// 清假值计数；假值先计数，连续两次才清标记关门控。单次假值多是
    /// 探针抖动 / 一拍量不到光标，立刻关会让门控真假交替刷屏、
    /// 右键按下赶上假值不触发；真离开输入框下一拍（320 ms）假值
    /// 就到，迟滞只晚一拍。私密另有 Privacy 消息立刻作废，不靠这里。
    pub(super) fn note_editable(&mut self, session: SessionId, editable: bool) -> bool {
        let Some(info) = self.sessions.get_mut(&session) else {
            return false;
        };
        // 桌面 / 终端宿主在 Server 侧再拦一道：DLL 侧排除只对新加载的
        // DLL 生效，Explorer / conhost 这类长驻进程里驻留的旧 DLL 还会
        // fail-open 报真（真机：桌面第一次、PowerShell 必现）。宿主名
        // 开会话时就报来了，旧 DLL 也报，不依赖 DLL 版本。报真直接
        // 按假处理且不走迟滞，门控立刻关、也不抢模式会话。
        if editable && app_excluded_from_voice(info.app.as_deref()) {
            if info.editable.is_some() || info.editable_false_streak == 0 {
                tracing::info!(
                    ?session,
                    app = info.app.as_deref().unwrap_or_default(),
                    "桌面/终端宿主报可编辑真值，Server 侧拦截"
                );
            }
            info.editable = None;
            info.editable_false_streak = info.editable_false_streak.saturating_add(1).max(2);
            return false;
        }
        let was = info.editable.is_some();
        if editable {
            info.editable_false_streak = 0;
            info.editable = Some(Instant::now());
        } else {
            info.editable_false_streak = info.editable_false_streak.saturating_add(1);
            if info.editable_false_streak >= 2 {
                info.editable = None;
            }
        }
        let effective = info.editable.is_some();
        if was != effective {
            tracing::info!(
                ?session,
                app = info.app.as_deref().unwrap_or_default(),
                editable = effective,
                "可编辑焦点变化，右键长按门控随之开关"
            );
        }
        effective
    }

    /// 显式失焦（Commit / 切输入法 / 前台丢失）立刻清可编辑标记，
    /// 不走迟滞：这些是确定信号，不是探针抖动。
    pub(super) fn clear_editable(&mut self, session: SessionId) {
        if let Some(info) = self.sessions.get_mut(&session) {
            info.editable = None;
            info.editable_false_streak = 0;
        }
    }

    /// 前台确认已无青简活跃（切到桌面 / 无青简窗口）：不管哪段语音都作废，
    /// 待上屏文本与组句前缀一并清，绝不延迟落进下一个输入框。
    pub(super) fn cancel_voice_foreground_lost(&mut self) {
        if let Some(session) = self.voice.active_session() {
            self.clear_editable(session);
            self.cancel_voice_focus_lost(session);
        }
        self.clicked = None;
        self.voice_pending = None;
        self.voice_retrigger = None;
        self.voice_prefix = None;
        // 前台已无青简：原因提示不管绑哪个会话都清、浮窗收起。
        self.voice_notice = None;
        self.voice_mouse_foreground_pid = None;
        if !self.voice.is_active() {
            self.voice_trigger = None;
        }
        self.refresh_voice_prompt();
    }

    /// 另一会话报来可编辑焦点 / 模式变化，说明前台已切到别的应用：
    /// 鼠标段没有键盘路的失焦松开通知，在这里立刻作废，别继续录、
    /// 浮窗停旧锚点、文本整份丢弃。键盘段靠 DLL 失焦发松开收尾，
    /// 不在这里动（双触发连带：两路失焦都收尾，路径不同）。
    pub(super) fn cancel_mouse_voice_if_focus_moved(&mut self, session: SessionId) {
        // 前台已切到别的会话：旧会话的原因提示先清（双触发同口径，
        // 不只鼠标段），别把提示留在新应用上。
        if self
            .voice_notice
            .as_ref()
            .is_some_and(|(owner, _, _, _)| *owner != session)
        {
            self.voice_notice = None;
            if !self.voice.is_active() {
                self.voice_mouse_foreground_pid = None;
            }
            self.refresh_voice_prompt();
        }
        if self.voice_trigger != Some(VoiceTrigger::Mouse) {
            return;
        }
        if let Some(owner) = self.voice.active_session()
            && owner != session
        {
            tracing::info!(?owner, ?session, "前台切到别的应用，鼠标语音段作废");
            self.cancel_voice_focus_lost(owner);
            self.voice_trigger = None;
            self.refresh_voice_prompt();
            self.sync_mouse_gate();
        }
    }

    /// 焦点丢失 / 切走输入法：正在录的立刻作废、待上屏的语音文本一并丢，
    /// 绝不延迟落进下一个输入框。组句前缀也不交回（焦点已不在原处）。
    pub(super) fn cancel_voice_focus_lost(&mut self, session: SessionId) {
        if self.voice.is_active_for(session) {
            tracing::info!(?session, "焦点丢失，语音录音作废，结果丢弃");
            self.voice.cancel_for(session);
        }
        if self
            .voice_prefix
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.voice_prefix = None;
        }
        if self
            .clicked
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.clicked = None;
        }
        if self
            .voice_pending
            .as_ref()
            .is_some_and(|(owner, _, _)| *owner == session)
        {
            self.voice_pending = None;
        }
        if self
            .voice_retrigger
            .as_ref()
            .is_some_and(|(owner, _, _, _, _)| *owner == session)
        {
            self.voice_retrigger = None;
        }
        if self
            .voice_field
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.voice_field = None;
        }
        // 失焦会话的原因提示一并清，浮窗不在新焦点处残留。
        self.clear_voice_notice_for(session);
        if !self.voice.is_active() {
            self.voice_trigger = None;
            self.voice_mouse_foreground_pid = None;
        }
        self.refresh_voice_prompt();
    }

    /// 记下 DLL 上报的字段等级 / 代次（`Poll` / `SyncMode` 共用）：
    /// 代次变化（字段已换）、或等级不是确知普通（私密 / 未知），
    /// 正在录的这一段与待上屏文本立即作废。未知不靠迟滞拖延：
    /// 探针查不到作用域、字段身份失效都报未知，继续录就是在
    /// 没确认的字段里采集。作废走 `cancel_voice_focus_lost`，
    /// 待上屏与组句前缀一并清，绝不延迟落进下一个字段。
    pub(super) fn note_field_report(
        &mut self,
        session: SessionId,
        grade: qingjian_platform::protocol::FieldGrade,
        generation: u64,
    ) {
        use qingjian_platform::protocol::FieldGrade;
        let prev_generation = self
            .sessions
            .get(&session)
            .map_or(0, |info| info.generation);
        if let Some(info) = self.sessions.get_mut(&session) {
            info.grade = grade;
            info.generation = generation;
        }
        let field_changed = prev_generation != 0 && generation != prev_generation;
        let not_ordinary = grade != FieldGrade::Ordinary;
        let voice_here = self.voice.is_active_for(session)
            || self
                .voice_retrigger
                .as_ref()
                .is_some_and(|(owner, _, _, _, _)| *owner == session)
            || self
                .voice_pending
                .as_ref()
                .is_some_and(|(owner, _, _)| *owner == session)
            || self
                .voice_prefix
                .as_ref()
                .is_some_and(|(owner, _)| *owner == session);
        // 原因提示绑定原代次：切代次 / 非普通立刻清，哪怕
        // 此刻没在录音（提示显示期间切私密框最常见）。
        let notice_stale =
            self.voice_notice
                .as_ref()
                .is_some_and(|(owner, bound_generation, _, _)| {
                    *owner == session && (*bound_generation != generation || not_ordinary)
                });
        if notice_stale {
            self.voice_notice = None;
            if !self.voice.is_active() {
                self.voice_mouse_foreground_pid = None;
            }
        }
        if voice_here && (field_changed || not_ordinary) {
            tracing::info!(
                ?session,
                ?grade,
                generation,
                prev_generation,
                "字段已换或非确知普通，语音段作废"
            );
            self.cancel_voice_focus_lost(session);
        } else if notice_stale {
            self.refresh_voice_prompt();
        }
    }

    /// 原子触发落报（v15 `VoiceKey` 按下同条携带等级 /
    /// 代次）：同会话、同字段、代次绑定的有序最新上报，
    /// 在判开录之前落。只靠 `SyncMode` / `Poll` 时冷
    /// 点击的最新等级 / 代次落后已存值，会被新鲜期 /
    /// 代次拒绝且无 notice（B18：DLL Ordinary gen4、
    /// Server down Ordinary gen3）。落报口径与
    /// `SyncMode` 一致：代次变化 / 非普通先作废在途段
    /// （`note_field_report`），普通才刷新可编辑真值
    /// 并认模式会话（按下本身是该会话的前台击键证据，
    /// 同 `SyncMode` editable 抢占口径）；私密 / 未知
    /// 不刷新、不抢占，照样 fail-closed。代次 0 是
    /// 「从没报过」的保留值，不认。返回是否落报。
    pub(super) fn note_atomic_voice_field(
        &mut self,
        session: SessionId,
        grade: qingjian_platform::protocol::FieldGrade,
        generation: u64,
    ) -> bool {
        use qingjian_platform::protocol::FieldGrade;
        if generation == 0 || !self.sessions.contains_key(&session) {
            tracing::info!(
                ?session,
                ?grade,
                generation,
                "voice atomic field report rejected: no session or zero generation"
            );
            return false;
        }
        let prev_grade = self.sessions.get(&session).map(|info| info.grade);
        let prev_generation = self
            .sessions
            .get(&session)
            .map_or(0, |info| info.generation);
        // 倒退 / 同代次升级等无效落报整份拒绝：不改已存
        // 等级代次、不刷新可编辑真值、不复活旧标记；
        // 返回 false，调用方禁止本次触发（不能沿已存
        // 新鲜 Ordinary 开录，v15 安全回归）。
        if !atomic_report_accepted(
            prev_grade.unwrap_or(qingjian_platform::protocol::FieldGrade::Unknown),
            prev_generation,
            grade,
            generation,
        ) {
            tracing::info!(
                ?session,
                ?grade,
                generation,
                ?prev_grade,
                prev_generation,
                "voice atomic field report rejected: stale or conflicting generation"
            );
            return false;
        }
        self.note_field_report(session, grade, generation);
        if grade == FieldGrade::Ordinary {
            self.note_editable(session, true);
            let voice_owner = self.voice.active_session();
            if voice_owner.is_none_or(|owner| owner == session) {
                self.cancel_mouse_voice_if_focus_moved(session);
                self.activate_mode(session);
                self.handle_ime_active();
            }
        } else {
            // 非普通不走迟滞拖延：等级已落非普通，分类
            // 立刻拒绝；可编辑标记一并清，交付守卫同步关。
            self.clear_editable(session);
        }
        tracing::info!(
            ?session,
            ?grade,
            generation,
            ?prev_grade,
            prev_generation,
            "voice atomic field report applied before trigger decision"
        );
        true
    }

    /// 语音文本现在能不能交回这个会话上屏：字段仍是普通可编辑
    /// （非私密、非排除宿主、可编辑标记没被显式清掉）、青简仍是
    /// 当前输入法且模式会话就是它。Final、失败时交回组句前缀、
    /// 待上屏取走、Finishing 再触发共用这一道守卫；字段已切到
    /// 私密 / 未知就丢弃，迟到文本不延迟落进下一个字段。
    /// 不判新鲜期：语音期间 SyncMode 停发，上报必然变旧，
    /// 显式失焦 / 私密翻转清标记才是字段已换的信号。
    pub(super) fn voice_delivery_allowed(&self, session: SessionId) -> bool {
        // 绑定代次复核：这一段开录时绑的字段代次与当前上报对不上
        // （字段已换，哪怕新字段也是普通），迟到 Final 整份丢弃。
        // 没绑定（开录失败交回拼音前缀等）不判这一项，其余判据照旧。
        let bound_ok = match self.voice_field {
            Some((owner, generation)) if owner == session => self
                .sessions
                .get(&session)
                .is_some_and(|info| info.generation == generation),
            _ => true,
        };
        self.ime_active
            && self.mode_session == Some(session)
            && bound_ok
            && self.field_class(session, None) == FieldClass::Ordinary
    }

    /// 记一记 Finishing 期间的再触发：绑定当前字段代次与按下
    /// 时刻，交付时复核（见 `advance_voice`）。代次取开录绑定
    /// 的那一份，没有绑定时取会话当前上报。
    fn note_retrigger(
        &mut self,
        session: SessionId,
        source: VoiceTrigger,
        rect: Option<ScreenRect>,
    ) {
        let generation = match self.voice_field {
            Some((owner, generation)) if owner == session => generation,
            _ => self
                .sessions
                .get(&session)
                .map_or(0, |info| info.generation),
        };
        self.voice_retrigger = Some((session, source, rect, generation, Instant::now()));
    }

    /// 触发按下 / 抬起：DLL 协议 `VoiceKey` 与右键长按钩子共用这一条。
    /// 已在语音中的会话再收到按下，是 DLL 量到光标后补发的锚点更新，
    /// 只换浮窗锚点，不重复走开录音（组句前缀已交回过，不能再交一次）。
    pub(super) fn handle_voice_key(
        &mut self,
        session: SessionId,
        down: bool,
        rect: Option<ScreenRect>,
        anchor_only: bool,
        source: VoiceTrigger,
    ) {
        self.handle_voice_key_at(session, down, rect, anchor_only, source, None);
    }

    /// `pressed_ago` 是右键按下距今多久（钩子报）：开录复核把可编辑
    /// 真值年龄折回按下那一刻判 500 ms 新鲜期。键盘触发为 `None`。
    pub(super) fn handle_voice_key_at(
        &mut self,
        session: SessionId,
        down: bool,
        rect: Option<ScreenRect>,
        anchor_only: bool,
        source: VoiceTrigger,
        pressed_ago: Option<Duration>,
    ) {
        if anchor_only && !down {
            // 锚点补发只该带 down=true；带 false 的是异常发送端，别凭它掐段。
            return;
        }
        if down && !anchor_only {
            // 定位误触发报告（左键双击弹提示等）：每记真实触发按下记
            // 来源 / 会话 / 宿主，不记文本与音频。锚点补发不记（常规路径）。
            // 脱敏诊断事件：只记状态，不记文本 / 路径。CI 烟测靠它
            // 分清触发到达 Server 后卡在哪一段（等级 / 代次 / 模式
            // 会话 / 识别可用），与 DLL 侧 hotkey 判定日志对齐。
            tracing::info!(
                ?session,
                ?source,
                app = self
                    .sessions
                    .get(&session)
                    .and_then(|info| info.app.as_deref())
                    .unwrap_or_default(),
                available = self.voice.available(),
                grade = ?self.sessions.get(&session).map(|info| info.grade),
                generation = self
                    .sessions
                    .get(&session)
                    .map_or(0, |info| info.generation),
                mode_session = ?self.mode_session,
                ime_active = self.ime_active,
                "voice trigger down received"
            );
        }
        if down {
            if anchor_only {
                // 量到光标后的锚点补发：只在这一段还在语音中时换锚点；
                // 已结束的补发直接丢，绝不凭它重开录音。
                // 每段语音都来一记的常规路径，debug 即可，别占 info。
                tracing::debug!(
                    ?session,
                    ?rect,
                    active = self.voice.is_active_for(session),
                    "语音浮窗锚点补发"
                );
                // 迟到锚点只认原会话、绑定仍成立的提示：切字段 /
                // 切应用后补发不许把旧提示重新摆出来或挪到新处。
                let notice_here = self.voice_notice_current().is_some()
                    && self
                        .voice_notice
                        .as_ref()
                        .is_some_and(|(owner, _, _, _)| *owner == session);
                if self.voice.is_active_for(session) || notice_here {
                    // 锚点补发到了（像样与否都算 DLL 量完了）：结束等待，
                    // 浮窗立刻显示——像样贴光标，不像样 / 没量到用鼠标兜底。
                    self.voice_prompt_anchor_wait = None;
                    match rect {
                        // 量到的光标矩形像样才贴过去；退化 / 屏幕外假矩形
                        // 会让浮窗画不出来或摆到看不见处，宁可留在退路锚点。
                        Some(rect) if plausible_caret_rect(rect) => {
                            self.voice_prompt_rect = Some(rect);
                        }
                        Some(rect) => {
                            tracing::warn!(
                                ?session,
                                ?rect,
                                "语音浮窗锚点矩形不像光标，保留退路锚点"
                            );
                        }
                        None => {}
                    }
                }
            } else if self.voice.is_active() {
                // Finishing（已松开等结果）期间同一条路又按下：记住仍
                // 按住，交付后立刻开新一段（见 advance_voice），不吞话。
                // 录音中的重复按下（自动重复）不记。
                if self.voice_trigger == Some(source) && self.voice.is_finishing_for(session) {
                    self.note_retrigger(session, source, rect);
                    tracing::debug!(?session, ?source, "收尾期间再按下，交付后立即开新段");
                }
                // 已在语音中：只有同一条触发路、同一会话的重复按下才更新锚点；
                // 另一条路 / 别的会话的按下忽略，免得浮窗跳走或组句前缀被误交回。
                if self.voice_trigger == Some(source) && self.voice.is_active_for(session) {
                    if let Some(rect) = rect.filter(|rect| plausible_caret_rect(*rect)) {
                        self.voice_prompt_rect = Some(rect);
                    }
                } else {
                    tracing::debug!(?session, ?source, "语音进行中，忽略另一条路的触发按下");
                }
            } else {
                // 快速再次长按：旧原因提示先清，新一段开录 / 新
                // 原因提示随后覆盖，被拒绝也不遗留旧提示。
                self.voice_notice = None;
                // 记按下时前台进程：提示显示期间切到无青简应用
                // 靠它清（鼠标路 advance 已记，键盘路在这里记）。
                let foreground_pid = self.mouse_hook.foreground_pid();
                if foreground_pid != 0 {
                    self.voice_mouse_foreground_pid = Some(foreground_pid);
                }
                if rect.is_some() {
                    self.voice_prompt_rect = rect;
                }
                self.voice_key_down(session, pressed_ago);
                if self.voice.is_active_for(session) {
                    self.voice_trigger = Some(source);
                    // 锚点先记的可能是鼠标退路位置，光标锚点要等 DLL
                    // 补发。双触发都先等一等再摆浮窗，免得先贴鼠标再
                    // 跳光标（真机：键盘路也闪）；超时用退路锚点。
                    self.voice_prompt_anchor_wait = Some(Instant::now());
                }
            }
        } else if self.voice.is_active()
            && self.voice_trigger.is_some_and(|trigger| trigger != source)
        {
            // 另一条路的松开不掐这一段：谁开始的谁收尾。
            tracing::debug!(?session, ?source, "忽略非触发路的语音松开");
        } else {
            // Finishing 期间按住又松开：再触发作废，交付后不开新段。
            if self
                .voice_retrigger
                .as_ref()
                .is_some_and(|(owner, trigger, _, _, _)| *owner == session && *trigger == source)
            {
                self.voice_retrigger = None;
            }
            self.voice.key_up(session);
        }
        self.refresh_voice_prompt();
    }

    /// 把提示浮窗同步到状态机当前该显示的文字（按下 / 松开 / 每拍推进后调）：
    /// 文字没变不重画；不在语音中收起。没有锚点（老 DLL 没报 rect 且没组句过）
    /// 就不摆，语音本身不受影响。
    fn refresh_voice_prompt(&mut self) {
        // 原因提示只显示绑定仍成立的：过期 / 切私密未知 /
        // 新代次 / 其他应用 / 失焦一律清掉不摆。
        if self.voice_notice.is_some() && self.voice_notice_current().is_none() {
            self.voice_notice = None;
            if !self.voice.is_active() {
                self.voice_mouse_foreground_pid = None;
            }
        }
        let text = self
            .voice
            .prompt_text()
            .or_else(|| self.voice_notice_current().map(str::to_owned));
        // 右键触发等光标锚点中：浮窗先不摆，录音照常。锚点补发到会清
        // 等待并走到这里立刻显示；超时未到清等待，用鼠标位置兜底显示。
        // 这一段已结束（text 为空）也清等待，别留给下一段。
        if text.is_none() {
            self.voice_prompt_anchor_wait = None;
        } else if let Some(since) = self.voice_prompt_anchor_wait {
            if prompt_anchor_still_waiting(since, Instant::now()) {
                return;
            }
            self.voice_prompt_anchor_wait = None;
            tracing::info!("语音浮窗光标锚点超时未到，用鼠标位置兜底显示");
        }
        // 文字没变但锚点变了（贴光标的补发）也要重摆；都没变才跳过。
        // 原因提示同样靠锚点补发贴光标：没开始成时 DLL 也补发。
        let anchor = self.voice_prompt_rect.or(self.last_rect);
        // 文字与锚点都没变也定期重摆：候选窗被别处收掉 / 画失败时
        // 记录还以为显示着，不重摆浮窗就一直消失（真机：刚说话就没了）。
        let stale = self
            .voice_prompt_shown_at
            .is_none_or(|at| at.elapsed() >= PROMPT_RESHOW);
        if text == self.voice_prompt_shown
            && (text.is_none() || (anchor == self.voice_prompt_shown_rect && !stale))
        {
            if text.is_none() {
                // 没开始成（私密 / 模型缺失）：按下时记的锚点别留给下一段。
                self.voice_prompt_rect = None;
            }
            return;
        }
        match text {
            Some(text) => {
                let Some(rect) = anchor else {
                    return;
                };
                let frame = Frame {
                    preedit: vec![PreeditSegment {
                        text: text.clone(),
                        kind: PreeditKind::Typed,
                    }],
                    // 提示文字不是组句：不画光标（真机见文字后白色竖条）。
                    hide_cursor: true,
                    layout: LayoutMode::Horizontal,
                    appearance: Appearance::Dark,
                    ..Frame::default()
                };
                let mode = self.input_mode();
                self.candidates.show(frame, mode, rect, None);
                // 浮窗占了候选窗：清掉候选的已显示记录，免得 reconcile 以为
                // 候选还画着（unchanged 不重画）或收尾时误判不收浮窗。
                self.last_shown = None;
                tracing::debug!(?rect, "语音提示浮窗显示");
                self.voice_prompt_shown = Some(text);
                self.voice_prompt_shown_rect = Some(rect);
                self.voice_prompt_shown_at = Some(Instant::now());
            }
            None => {
                if self.voice_prompt_shown.is_some() {
                    tracing::debug!("语音提示浮窗收起");
                }
                self.voice_prompt_shown = None;
                self.voice_prompt_shown_rect = None;
                self.voice_prompt_shown_at = None;
                self.voice_prompt_rect = None;
                // 浮窗显示期间候选窗归浮窗（reconcile 让路、last_shown 已清），
                // 收尾无条件收；之后组句的 reconcile 会按新帧重画候选。
                self.candidates.hide();
            }
        }
    }

    fn voice_key_down(&mut self, session: SessionId, pressed_ago: Option<Duration>) {
        self.voice_key_down_checked(session, pressed_ago, false);
    }

    /// `retrigger` 是 Finishing 期间按住没松、交付后立即开的新段：
    /// 可编辑真值在 Poll 期必然变旧，改按落点守卫判（标记没被显式
    /// 清掉、非私密、模式会话与活跃标记都还在），其余判据相同。
    fn voice_key_down_checked(
        &mut self,
        session: SessionId,
        pressed_ago: Option<Duration>,
        retrigger: bool,
    ) {
        // 双触发共用这一道分级（右键另有门控先拦，键盘触发键在旧
        // DLL 里没门控，靠这里）：只有普通可编辑字段开录音，私密与
        // 未知（会话不在 / 没确认过 / 真值过期 / 连续假值 / 桌面终端
        // 宿主）一律不采集。DLL 侧已拦一道，这里是第二道，私密状态
        // 以 `Privacy` 消息记下的为准。不伪造门控真值：旧逻辑触发时
        // 自己补记 editable / mode_session / ime_active，停报窗口里
        // 也能在无输入框处开录、Final 还能落进旧字段。
        // 再触发不判新鲜期（Poll 期真值必然变旧），其余判据相同，
        // 模式会话与活跃标记在下面一并判。
        let fresh = (!retrigger).then(|| EDITABLE_PRESS_FRESH + pressed_ago.unwrap_or_default());
        let (class, reject) = self.field_class_reason(session, fresh);
        if class != FieldClass::Ordinary {
            let info = self.sessions.get(&session);
            let app = info
                .and_then(|info| info.app.as_deref())
                .unwrap_or_default();
            // 精确拒绝原因 + 已存等级 / 代次 / 真值年龄
            // （B18）：与 DLL 按下日志的 grade/generation
            // 对照，分清落后上报还是真未知。只记状态。
            tracing::info!(
                ?session,
                ?class,
                reject = reject.map(FieldReject::label).unwrap_or_default(),
                app,
                grade = ?info.map(|info| info.grade),
                generation = info.map_or(0, |info| info.generation),
                editable_age_ms = info
                    .and_then(|info| info.editable)
                    .map(|at| at.elapsed().as_millis()),
                false_streak = info.map_or(0, |info| info.editable_false_streak),
                mode_session = ?self.mode_session,
                ime_active = self.ime_active,
                "voice trigger rejected by field class"
            );
            return;
        }
        if self.mode_session != Some(session) || !self.ime_active {
            tracing::info!(
                ?session,
                mode_session = ?self.mode_session,
                ime_active = self.ime_active,
                "语音触发时门控真值不成立，不录音"
            );
            return;
        }
        // 只判总开关：键盘触发键没配（hotkey 空）只关键盘那条路，
        // 右键长按照常能触发；DLL 那边没下发触发键就不会报键盘按下。
        if !self.config.voice.enabled {
            return;
        }
        if !self.voice.available() {
            if let Some(reason) =
                unavailable_reason(&self.config.voice, self.voice_user_dirs.as_ref(), false)
            {
                self.voice.set_status(reason.clone());
                self.set_voice_notice(session, reason);
                tracing::info!(
                    ?session,
                    "voice notice set: recognizer unavailable, prompt pending anchor"
                );
                // 先等光标锚点补发再显示，免得先贴鼠标再跳光标（真机）；
                // 超时没补发用退路锚点显示，同右键浮窗等待。
                self.voice_prompt_anchor_wait = Some(Instant::now());
            }
            return;
        }
        // 组句中触发：先把拼音原样落定，接在语音文本前面一起交回 DLL，
        // 免得组句缓冲与语音上屏互相踩（`commit_voice` 不碰缓冲区）。
        let prefix = if self.focused == Some(session) && self.composing() {
            let raw = self.commit_raw_for(session);
            self.focused = Some(session);
            raw
        } else {
            None
        };
        if self.voice.key_down(session) {
            self.voice_notice = None;
            self.voice_prefix = prefix.map(|text| (session, text));
            // 绑定开录这一刻的字段代次，交付时复核（见 voice_delivery_allowed）。
            self.voice_field = self
                .sessions
                .get(&session)
                .map(|info| (session, info.generation));
            self.ensure_focus(session);
        } else {
            // 没开始成（录音开不起来等）：原因浮窗短暂显示，别零反馈。
            if let Some(status) = self.voice.status() {
                let status = status.to_owned();
                self.set_voice_notice(session, status);
                self.voice_prompt_anchor_wait = Some(Instant::now());
                tracing::info!(
                    ?session,
                    "voice notice set: recording failed to start, prompt pending anchor"
                );
            }
            if let Some(text) = prefix {
                // 没开始成（录音开不起来）：落定的拼音照样交回，别丢字。
                self.deliver_voice_text(session, text);
            }
        }
    }

    /// 推进语音状态机一拍（工人循环 `tick` 与 DLL `Poll` 都调）：
    /// 最终文本上屏，失败只记状态；组句落定的前缀无论成败都交回。
    pub(super) fn advance_voice(&mut self) {
        // 先取右键长按事件：长按到点的按下要尽快开录音，松开要尽快收尾。
        // 浮窗先不摆：右键按下处（零宽一行高）只记作兜底锚点，等 DLL
        // 收到 `voice_active` 跳变后量光标矩形补发锚点再贴光标显示；
        // 超时 / 量不到才用按下处兜底（见 `PROMPT_ANCHOR_WAIT`）。
        for event in self.mouse_hook.drain() {
            match event {
                MouseVoice::Down {
                    session,
                    pos,
                    pressed_ago_ms,
                } => {
                    // 事件在通道里攒过：取走时再判一次门控（真值折回
                    // 按下那一刻判 500 ms 新鲜期），焦点已不在输入框
                    // 就丢弃，绝不在无输入框处开录音。
                    let pressed_ago = Duration::from_millis(pressed_ago_ms);
                    let rect = ScreenRect {
                        left: pos.0,
                        top: pos.1,
                        right: pos.0,
                        bottom: pos.1.saturating_add(20),
                    };
                    if !self.mouse_down_eligible(session, pressed_ago) {
                        // Finishing 期间再按下赶上探针抖动：先记再触发，
                        // 交付时按落点守卫复核，恢复普通就开新段；
                        // 直接丢弃则用户还按着也永远唤不起（B18）。
                        if self.voice_trigger == Some(VoiceTrigger::Mouse)
                            && self.voice.is_finishing_for(session)
                        {
                            self.note_retrigger(session, VoiceTrigger::Mouse, Some(rect));
                            tracing::info!(?session, "收尾期间再按下门控暂不成立，记再触发待复核");
                        } else {
                            let (class, reject) = self.field_class_reason(
                                session,
                                Some(EDITABLE_PRESS_FRESH + pressed_ago),
                            );
                            tracing::info!(
                                ?session,
                                ?class,
                                reject = reject.map(FieldReject::label).unwrap_or_default(),
                                grade = ?self.sessions.get(&session).map(|info| info.grade),
                                generation = self
                                    .sessions
                                    .get(&session)
                                    .map_or(0, |info| info.generation),
                                mode_session = ?self.mode_session,
                                ime_active = self.ime_active,
                                available = self.voice.available(),
                                "voice mouse trigger rejected by field class"
                            );
                        }
                        continue;
                    }
                    self.voice_mouse_foreground_pid = Some(self.mouse_hook.foreground_pid());
                    self.handle_voice_key_at(
                        session,
                        true,
                        Some(rect),
                        false,
                        VoiceTrigger::Mouse,
                        Some(pressed_ago),
                    );
                }
                MouseVoice::Up { session } => {
                    self.handle_voice_key(session, false, None, false, VoiceTrigger::Mouse);
                }
            }
        }
        // 鼠标段录音中 / 原因提示显示期间前台切走（Alt+Tab 到
        // 别的应用）：立刻作废 / 清提示收浮窗。另一应用的
        // SyncMode / ModeChanged 也会取消，但切到没青简会话的
        // 应用时没人报消息（真机：第一次切浮窗不消失），靠这里盯。
        // 本进程窗口（状态条菜单）不算切走；查不到前台（0）不误杀。
        // 键盘段录音不走这里（DLL 失焦松开收尾），提示期双路同盯。
        let foreground_owner = if self.voice_trigger == Some(VoiceTrigger::Mouse) {
            self.voice.active_session()
        } else if self.voice_notice_current().is_some() {
            self.voice_notice.as_ref().map(|(owner, _, _, _)| *owner)
        } else {
            None
        };
        if let Some(owner) = foreground_owner
            && let Some(start_pid) = self.voice_mouse_foreground_pid
            && foreground_left(
                start_pid,
                self.mouse_hook.foreground_pid(),
                std::process::id(),
            )
        {
            tracing::info!(?owner, start_pid, "前台切走，语音段 / 原因提示作废");
            if self.voice.is_active_for(owner) {
                self.cancel_voice_focus_lost(owner);
            } else {
                self.clear_voice_notice_for(owner);
            }
            self.voice_trigger = None;
            self.voice_mouse_foreground_pid = None;
            self.refresh_voice_prompt();
            self.sync_mouse_gate();
        }
        // 提示绑定失效 / 过期每拍清，不靠消息到达。
        self.prune_voice_notice();
        let Some(outcome) = self.voice.advance() else {
            // 还在说话 / 等结果：Partial 变了就刷新浮窗。
            self.refresh_voice_prompt();
            return;
        };
        // 这一段结束了（上屏或出错）：浮窗在下面按结果同步
        // （Final 收起、Failed 转原因提示），别先 refresh 把
        // 锚点清掉——异步录音错误在锚点等待内到达时，原因
        // 提示没锚点可摆，用户零反馈（B18）。
        self.voice_trigger = None;
        // 前台进程号先留着：Failed 转原因提示后靠它盯切应用，
        // Final / 无提示在下面清掉。
        match outcome {
            VoiceOutcome::Final { session, text } => {
                let prefix = self.take_voice_prefix(session);
                // 会话已关（应用退了）：文本没处落，丢弃并记一笔，别落进别的会话。
                // 识别期间焦点已离开输入框 / 切走输入法：结果丢弃，
                // 绝不挂到待上屏通道等下一个输入框（真机：点回输入框旧文上屏）。
                // 只看有没有被显式清掉，不看新鲜期：语音期间 SyncMode 停发，
                // 上报时刻必然变旧，拿新鲜期判会把正常一段也丢掉。
                if !self.sessions.contains_key(&session) {
                    tracing::debug!(?session, "语音会话已关，最终文本丢弃");
                } else if !self.voice_delivery_allowed(session) {
                    tracing::info!(
                        ?session,
                        ime_active = self.ime_active,
                        "语音最终文本到达时焦点已不在输入框，丢弃不上屏"
                    );
                } else {
                    let committed = self.engine.commit_voice(&text);
                    self.deliver_voice_text(session, prefix + &committed);
                }
            }
            VoiceOutcome::Failed { session } => {
                let prefix = self.take_voice_prefix(session);
                // 前缀与 Final 同一道守卫：焦点已离开 / 落进私密框就不交回，
                // 免得旧拼音延迟落进下一个输入框。原因提示同守卫：
                // 还在原普通字段才摆浮窗，切走 / 私密不提示。
                if self.voice_delivery_allowed(session) {
                    if !prefix.is_empty() {
                        self.deliver_voice_text(session, prefix);
                    }
                    // 异步失败（无设备 / 识别错误 / 超时 / 静音）原因
                    // 只记在状态里，不转 notice 用户什么都看不到；
                    // 双触发共用这一路。状态缺失也给兜底文案，
                    // 不零反馈。
                    let status = self
                        .voice
                        .status()
                        .map(str::to_owned)
                        .unwrap_or_else(|| "语音输入失败，请重试".to_owned());
                    self.set_voice_notice(session, status);
                    tracing::info!(?session, "voice notice set: segment failed");
                }
            }
        }
        self.refresh_voice_prompt();
        // 这一段已交付 / 作废，字段绑定随之解除；再触发开新段时重绑。
        self.voice_field = None;
        // Finishing 期间又按下且交付这一刻仍按住：立即开新一段，
        // 用户这句话不吞。开不成（私密 / 焦点已走）记日志收尾，
        // 浮窗不显示，用户松开重按即可。
        if let Some((session, source, rect, generation, pressed_at)) = self.voice_retrigger.take() {
            // 再触发绑定复核：按下后换了字段（代次变）或按下证据
            // 过期，旧按下不许在新字段延寿开录；等级 / 模式会话 /
            // 活跃标记由 voice_key_down_checked 再判一道。
            let generation_ok = self
                .sessions
                .get(&session)
                .is_some_and(|info| info.generation == generation);
            if !generation_ok || pressed_at.elapsed() > RETRIGGER_MAX_AGE {
                tracing::info!(
                    ?session,
                    ?source,
                    generation,
                    generation_ok,
                    age_ms = pressed_at.elapsed().as_millis(),
                    "voice retrigger dropped: field changed or press expired"
                );
            } else {
                if rect.is_some() {
                    self.voice_prompt_rect = rect;
                }
                self.voice_key_down_checked(session, None, true);
            }
            if self.voice.is_active_for(session) {
                self.voice_trigger = Some(source);
                // 右键再触发的新段同样先等光标锚点；这一段 voice_active
                // 没跳变、DLL 可能不补发，超时后鼠标位置兜底，不会无提示。
                self.voice_prompt_anchor_wait = (source == VoiceTrigger::Mouse).then(Instant::now);
                tracing::info!(?session, ?source, "交付后仍按住，立即开新一段语音");
            } else {
                tracing::info!(?session, ?source, "再触发开新段失败，松开重按");
            }
            self.refresh_voice_prompt();
        }
        if !self.voice.is_active() && self.voice_notice.is_none() {
            self.voice_mouse_foreground_pid = None;
        }
    }

    /// 作废这个会话的语音（私密变真、会话关闭时调）。
    pub(super) fn cancel_voice_for(&mut self, session: SessionId) {
        // 已入待上屏通道的文本（Final / 候选点击）一并清：落进私密框 /
        // 会话关闭后绝不能再交付，守卫只在入队时判、交付时不复核。
        if self
            .clicked
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.clicked = None;
        }
        if self
            .voice_pending
            .as_ref()
            .is_some_and(|(owner, _, _)| *owner == session)
        {
            self.voice_pending = None;
        }
        if self
            .voice_retrigger
            .as_ref()
            .is_some_and(|(owner, _, _, _, _)| *owner == session)
        {
            self.voice_retrigger = None;
        }
        self.voice.cancel_for(session);
        // 私密 / 会话关闭：该会话原因提示一并清，不残留浮窗。
        self.clear_voice_notice_for(session);
        if !self.voice.is_active() {
            self.voice_trigger = None;
            self.voice_mouse_foreground_pid = None;
        }
        self.refresh_voice_prompt();
        if self
            .voice_prefix
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            // 前缀是用户已敲的拼音：还满足上屏守卫才交回（私密框 / 会话已关就丢）。
            let prefix = self.take_voice_prefix(session);
            if self.voice_delivery_allowed(session) {
                self.deliver_voice_text(session, prefix);
            }
        }
        if self
            .voice_field
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.voice_field = None;
        }
    }

    /// 这个会话正在语音中（下发 `InputSettings.voice_active` / `Update.voice_active`）。
    pub(super) fn voice_active_for(&self, session: SessionId) -> bool {
        self.voice.is_active_for(session)
    }

    /// 任一会话正在语音中（工人循环加密节拍用）。
    pub(super) fn voice_active(&self) -> bool {
        self.voice.is_active()
    }

    fn take_voice_prefix(&mut self, session: SessionId) -> String {
        if self
            .voice_prefix
            .as_ref()
            .is_some_and(|(owner, _)| *owner == session)
        {
            self.voice_prefix
                .take()
                .map(|(_, text)| text)
                .unwrap_or_default()
        } else {
            String::new()
        }
    }

    /// 把语音上屏文本挂到语音待上屏通道（与候选点击分开，带时效），
    /// DLL 下一拍 `Poll` 经 `Update.commit` 取走，取走时复核时效与
    /// 落点；赶在轮询前敲了键就接在按键结果前面。
    fn deliver_voice_text(&mut self, session: SessionId, text: String) {
        if text.is_empty() {
            return;
        }
        let pending = match self.voice_pending.take() {
            Some((owner, old, _)) if owner == session => old + &text,
            _ => text,
        };
        self.voice_pending = Some((session, pending, Instant::now()));
    }
}

/// 宿主是不是桌面 / 终端类：语音触发不接管（右键保留菜单 / 粘贴，
/// 键盘触发键不吃）。与 DLL 侧 `host_excluded_from_voice` 同表，
/// Server 侧是兜底——旧 DLL 驻留在 Explorer / conhost 里时 DLL 侧
/// 排除不生效，这里按开会话报来的宿主名拦。名字归一：去路径、
/// 小写、`.exe` 可有可无。
fn app_excluded_from_voice(app: Option<&str>) -> bool {
    const EXCLUDED: &[&str] = &[
        "explorer",
        "powershell",
        "powershell_ise",
        "pwsh",
        "cmd",
        "conhost",
        "openconsole",
        "windowsterminal",
        "wt",
    ];
    let Some(app) = app else { return false };
    let name = app.rsplit(['\\', '/']).next().unwrap_or(app);
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    EXCLUDED.contains(&name)
}

/// 量到的光标矩形像不像样：宽不为负、高在一行量级、不是全零。
/// Chromium 子上下文 / 非输入区量出的退化矩形不拿来摆浮窗。
fn plausible_caret_rect(rect: ScreenRect) -> bool {
    let height = rect.bottom.saturating_sub(rect.top);
    rect.right >= rect.left && (4..=300).contains(&height)
}

/// 右键触发后还在等光标锚点补发吗：等待期内浮窗不摆，
/// 到 `PROMPT_ANCHOR_WAIT` 就用鼠标位置兜底显示。
fn prompt_anchor_still_waiting(since: Instant, now: Instant) -> bool {
    now.duration_since(since) < PROMPT_ANCHOR_WAIT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_and_terminal_hosts_excluded() {
        for app in [
            "explorer.exe",
            "Explorer.EXE",
            "powershell.exe",
            "pwsh",
            "cmd.exe",
            "conhost.exe",
            "OpenConsole.exe",
            "WindowsTerminal.exe",
            "wt.exe",
            r"C:\Windows\explorer.exe",
        ] {
            assert!(app_excluded_from_voice(Some(app)), "{app}");
        }
        for app in ["Notepad.exe", "Code.exe", "chrome.exe", "Weixin.exe", ""] {
            assert!(!app_excluded_from_voice(Some(app)), "{app}");
        }
        assert!(!app_excluded_from_voice(None));
    }

    #[test]
    fn prompt_waits_for_caret_anchor_then_falls_back() {
        let start = Instant::now();
        // 补发正常约 370 ms 到：这之前浮窗不摆，不先贴鼠标。
        assert!(prompt_anchor_still_waiting(
            start,
            start + Duration::from_millis(370)
        ));
        assert!(prompt_anchor_still_waiting(
            start,
            start + Duration::from_millis(599)
        ));
        // 600 ms 还没到：兜底显示，不能一直没提示。
        assert!(!prompt_anchor_still_waiting(
            start,
            start + Duration::from_millis(600)
        ));
        assert!(!prompt_anchor_still_waiting(
            start,
            start + Duration::from_secs(5)
        ));
    }

    // ---- batch35 自动测试补齐：门控 / 迟滞 / 双触发判定（纯逻辑） ----

    struct AvailableTranscriber;
    impl qingjian_core::voice::Transcriber for AvailableTranscriber {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _sample_rate: u32) {}
        fn feed(&mut self, _samples: &[i16]) {}
        fn finish(&mut self) {}
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<qingjian_core::voice::TranscriptEvent> {
            None
        }
    }

    /// 识别方异步报错：开录成功后第一拍 advance 交 Error，
    /// 模拟无麦克风 / 识别失败的异步 Failed（B18 零反馈）。
    struct ErrorTranscriber;
    impl qingjian_core::voice::Transcriber for ErrorTranscriber {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _sample_rate: u32) {}
        fn feed(&mut self, _samples: &[i16]) {}
        fn finish(&mut self) {}
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<qingjian_core::voice::TranscriptEvent> {
            Some(qingjian_core::voice::TranscriptEvent::Error(
                "没有麦克风".to_owned(),
            ))
        }
    }

    /// 假录音：start 同步成功、不发采样，异步失败由识别方
    /// Error 驱动；非 Windows 默认录音同步报错，开不了段。
    struct OkRecorder;
    impl crate::voice::Recorder for OkRecorder {
        fn start(
            &mut self,
            _events: std::sync::mpsc::SyncSender<crate::voice::RecordEvent>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn stop(&mut self) {}
    }

    /// 录音异步报错：start 成功后立刻发 RecordEvent::Error，
    /// 模拟麦克风被占用 / 设备拔掉的实际 recorder Error。
    struct ErrorRecorder;
    impl crate::voice::Recorder for ErrorRecorder {
        fn start(
            &mut self,
            events: std::sync::mpsc::SyncSender<crate::voice::RecordEvent>,
        ) -> Result<(), String> {
            let _ = events.send(crate::voice::RecordEvent::Error("麦克风被占用".to_owned()));
            Ok(())
        }
        fn stop(&mut self) {}
    }

    /// 录音同步起不来：start 直接 Err，走没开始成提示。
    struct StartFailRecorder;
    impl crate::voice::Recorder for StartFailRecorder {
        fn start(
            &mut self,
            _events: std::sync::mpsc::SyncSender<crate::voice::RecordEvent>,
        ) -> Result<(), String> {
            Err("没有录音设备".to_owned())
        }
        fn stop(&mut self) {}
    }

    fn router_with(app: &str) -> (Router, SessionId) {
        let mut router = Router::new(
            qingjian_core::Engine::new(qingjian_dictionary::Dictionary::default()),
            super::super::RouterConfig::default(),
        );
        let session = SessionId(1);
        router.sessions.insert(
            session,
            super::super::session::SessionInfo {
                app: Some(app.to_owned()),
                private: false,
                english: None,
                vietnamese: None,
                editable: Some(Instant::now()),
                editable_false_streak: 0,
                protocol: 0,
                grade: qingjian_platform::protocol::FieldGrade::Ordinary,
                generation: 1,
            },
        );
        router.mode_session = Some(session);
        router.ime_active = true;
        router.config.voice.enabled = true;
        router.config.voice.mouse_trigger = true;
        // 门控含识别可用性（batch45）：测试路由器装可用识别方
        router.voice.set_transcriber(Box::new(AvailableTranscriber));
        (router, session)
    }

    #[test]
    fn plausible_caret_rect_boundaries() {
        let ok = ScreenRect {
            left: 100,
            top: 100,
            right: 100,
            bottom: 120,
        };
        assert!(plausible_caret_rect(ok));
        // 高度下限 4、上限 300
        assert!(plausible_caret_rect(ScreenRect { bottom: 104, ..ok }));
        assert!(!plausible_caret_rect(ScreenRect { bottom: 103, ..ok }));
        assert!(plausible_caret_rect(ScreenRect { bottom: 400, ..ok }));
        assert!(!plausible_caret_rect(ScreenRect { bottom: 401, ..ok }));
        // 全零 / 反转矩形不像样
        assert!(!plausible_caret_rect(ScreenRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0
        }));
        assert!(!plausible_caret_rect(ScreenRect { right: 99, ..ok }));
    }

    #[test]
    fn note_editable_hysteresis_and_excluded_host() {
        let (mut router, session) = router_with("Notepad.exe");
        // 单次假值不清标记（探针抖动），第二次才清
        assert!(router.note_editable(session, false));
        assert!(!router.note_editable(session, false));
        // 真值恢复并清计数
        assert!(router.note_editable(session, true));
        assert!(router.note_editable(session, false));
        // 显式失焦立刻清，不走迟滞
        router.clear_editable(session);
        assert!(!router.voice_delivery_allowed(session));
        // 不存在的会话报假
        assert!(!router.note_editable(SessionId(99), true));
        // 排除宿主报真直接按假、不走迟滞（旧 DLL 驻留 Explorer/PowerShell）
        let (mut router, session) = router_with("powershell.exe");
        assert!(!router.note_editable(session, true));
        assert!(!router.voice_delivery_allowed(session));
    }

    #[test]
    fn mouse_gate_requires_fresh_nonprivate_editable() {
        let (mut router, session) = router_with("Notepad.exe");
        assert!(router.mouse_gate_eligible(session));
        // 单记假值是探针抖动（Electron 真假交替），迟滞内仍接管；
        // 连续两记才关门控
        router.note_editable(session, false);
        assert!(router.mouse_gate_eligible(session));
        router.note_editable(session, false);
        assert!(!router.mouse_gate_eligible(session));
        router.note_editable(session, true);
        assert!(router.mouse_gate_eligible(session));
        // 私密框关门控
        router.sessions.get_mut(&session).unwrap().private = true;
        assert!(!router.mouse_gate_eligible(session));
        router.sessions.get_mut(&session).unwrap().private = false;
        // 真值过期（停报）关门控；按下折回判定放行长按阈值内的
        if let Some(past) = Instant::now().checked_sub(Duration::from_millis(600)) {
            router.sessions.get_mut(&session).unwrap().editable = Some(past);
            assert!(!router.mouse_gate_eligible(session));
            assert!(router.mouse_down_eligible(session, Duration::from_millis(350)));
        }
        // 非模式会话 / 青简非当前输入法 / 配置关：都关
        router.note_editable(session, true);
        assert!(!router.mouse_gate_eligible(SessionId(2)));
        router.ime_active = false;
        assert!(!router.mouse_gate_eligible(session));
        router.ime_active = true;
        router.config.voice.mouse_trigger = false;
        assert!(!router.mouse_gate_eligible(session));
        // 排除宿主即使真值新鲜也关
        let (router, session) = router_with("explorer.exe");
        assert!(!router.mouse_gate_eligible(session));
    }

    #[test]
    fn both_triggers_reject_excluded_private_and_stale() {
        // 双触发连带：键盘与右键共用 voice_key_down_checked，
        // 排除宿主 / 私密 / 真值过期 / 假值迟滞中都不开录音。
        for app in ["explorer.exe", "powershell.exe", "Notepad.exe"] {
            let (mut router, session) = router_with(app);
            if app == "Notepad.exe" {
                router.sessions.get_mut(&session).unwrap().private = true;
            }
            for source in [VoiceTrigger::Keyboard, VoiceTrigger::Mouse] {
                router.handle_voice_key(session, true, None, false, source);
                assert!(!router.voice_active(), "{app} {source:?}");
            }
        }
        // 真值过期：键盘触发不开（桌面空白 Ctrl+Shift+空格真机问题）
        let (mut router, session) = router_with("Notepad.exe");
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(2)) {
            router.sessions.get_mut(&session).unwrap().editable = Some(past);
            router.handle_voice_key(session, true, None, false, VoiceTrigger::Keyboard);
            assert!(!router.voice_active());
        }
        // 锚点补发带 down=false 不掐段、不开录音
        let (mut router, session) = router_with("Notepad.exe");
        router.handle_voice_key(session, false, None, true, VoiceTrigger::Mouse);
        assert!(!router.voice_active());
    }

    #[test]
    fn delivery_allowed_requires_mode_ime_and_editable() {
        let (mut router, session) = router_with("Notepad.exe");
        assert!(router.voice_delivery_allowed(session));
        router.ime_active = false;
        assert!(!router.voice_delivery_allowed(session));
        router.ime_active = true;
        router.mode_session = Some(SessionId(2));
        assert!(!router.voice_delivery_allowed(session));
        router.mode_session = Some(session);
        router.sessions.get_mut(&session).unwrap().private = true;
        assert!(!router.voice_delivery_allowed(session));
    }

    // ---- 隐私分级：普通 / 私密 / 未知，未知不放行（双触发同判） ----

    #[test]
    fn classify_field_grades_private_unknown_ordinary() {
        let (router, session) = router_with("Notepad.exe");
        let base = router.sessions.get(&session).unwrap().clone();
        let fresh = Some(EDITABLE_PRESS_FRESH);
        // 新鲜真值 + 非私密 = 普通；单记假值迟滞内仍普通
        assert_eq!(
            classify_field(Some(&base), fresh, false, false),
            FieldClass::Ordinary
        );
        let mut jitter = base.clone();
        jitter.editable_false_streak = 1;
        assert_eq!(
            classify_field(Some(&jitter), fresh, false, false),
            FieldClass::Ordinary
        );
        // 私密压过一切：组句中、新鲜真值都不放行
        let mut private = base.clone();
        private.private = true;
        assert_eq!(
            classify_field(Some(&private), fresh, true, false),
            FieldClass::Private
        );
        // 从没确认过可编辑 = 未知：组句中也不豁免（旧键盘路组句
        // 直接报真开录，是 fail-open 的一处）
        let mut unconfirmed = base.clone();
        unconfirmed.editable = None;
        assert_eq!(
            classify_field(Some(&unconfirmed), fresh, true, false),
            FieldClass::Unknown
        );
        assert_eq!(
            classify_field(Some(&unconfirmed), None, false, false),
            FieldClass::Unknown
        );
        // 连续两记假值 = 未知，组句中同样
        let mut streak = base.clone();
        streak.editable_false_streak = 2;
        assert_eq!(
            classify_field(Some(&streak), fresh, true, false),
            FieldClass::Unknown
        );
        // 排除宿主 = 未知，新鲜真值也不算普通
        let mut excluded = base.clone();
        excluded.app = Some("explorer.exe".to_owned());
        assert_eq!(
            classify_field(Some(&excluded), fresh, true, false),
            FieldClass::Unknown
        );
        // 会话不在 = 未知
        assert_eq!(classify_field(None, fresh, true, true), FieldClass::Unknown);
        // 真值过期 = 未知；组句 / 语音进行中豁免新鲜期（SyncMode
        // 停发必然变旧），交付判定不判新鲜期
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(2)) {
            let mut stale = base.clone();
            stale.editable = Some(past);
            assert_eq!(
                classify_field(Some(&stale), fresh, false, false),
                FieldClass::Unknown
            );
            assert_eq!(
                classify_field(Some(&stale), fresh, true, false),
                FieldClass::Ordinary
            );
            assert_eq!(
                classify_field(Some(&stale), fresh, false, true),
                FieldClass::Ordinary
            );
            assert_eq!(
                classify_field(Some(&stale), None, false, false),
                FieldClass::Ordinary
            );
        }
    }

    #[test]
    fn privacy_flip_invalidates_editable_until_reconfirmed() {
        let (mut router, session) = router_with("Notepad.exe");
        assert!(router.voice_delivery_allowed(session));
        assert!(router.mouse_gate_eligible(session));
        // 同值重报不失效
        router.set_privacy(session, false);
        assert!(router.voice_delivery_allowed(session));
        // 切进私密框：私密等级，门控与交付立刻关
        router.set_privacy(session, true);
        assert_eq!(
            router.field_class(session, Some(EDITABLE_PRESS_FRESH)),
            FieldClass::Private
        );
        assert!(!router.voice_delivery_allowed(session));
        assert!(!router.mouse_gate_eligible(session));
        // 切回普通框：旧真值已失效，未知不放行，双触发都不开录，
        // 迟到文本也不交付；等 DLL 重新报真值才恢复
        router.set_privacy(session, false);
        assert_eq!(
            router.field_class(session, Some(EDITABLE_PRESS_FRESH)),
            FieldClass::Unknown
        );
        assert!(!router.voice_delivery_allowed(session));
        assert!(!router.mouse_gate_eligible(session));
        for source in [VoiceTrigger::Keyboard, VoiceTrigger::Mouse] {
            router.handle_voice_key(session, true, None, false, source);
            assert!(!router.voice_active(), "{source:?}");
        }
        assert!(router.note_editable(session, true));
        assert!(router.voice_delivery_allowed(session));
        assert!(router.mouse_gate_eligible(session));
    }

    #[test]
    fn poll_generation_change_or_private_drops_late_voice_text() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade, ServerMessage};

        // 录音中只走 Poll：切到另一个普通字段（代次变化）或私密框
        // （转 Private）时这一拍 Poll 必须先作废，待上屏的迟到文本
        // 不能赶在作废前被同一拍交付出去。
        for (grade, generation) in [(FieldGrade::Ordinary, 2), (FieldGrade::Private, 1)] {
            let (mut router, session) = router_with("Notepad.exe");
            router.voice_pending = Some((session, "迟到文本".to_owned(), Instant::now()));
            router.voice_prefix = Some((session, "ni".to_owned()));
            let reply = router.handle(ClientMessage::Poll {
                session,
                grade,
                generation,
            });
            let Some(ServerMessage::Update { commit, .. }) = reply else {
                panic!("Poll 应回 Update：{reply:?}");
            };
            assert_eq!(commit, None, "{grade:?}/{generation} 迟到文本不该交付");
            assert!(router.voice_pending.is_none());
            assert!(router.voice_prefix.is_none());
            let info = router.sessions.get(&session).unwrap();
            assert_eq!((info.grade, info.generation), (grade, generation));
        }
        // 对照：等级 / 代次没变时 Poll 照常交付待上屏文本。
        let (mut router, session) = router_with("Notepad.exe");
        router.voice_pending = Some((session, "正常文本".to_owned(), Instant::now()));
        let reply = router.handle(ClientMessage::Poll {
            session,
            grade: FieldGrade::Ordinary,
            generation: 1,
        });
        let Some(ServerMessage::Update { commit, .. }) = reply else {
            panic!("Poll 应回 Update：{reply:?}");
        };
        assert_eq!(commit.as_deref(), Some("正常文本"));
    }

    #[test]
    fn poll_ordinary_refreshes_editable_for_immediate_retrigger() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};

        // B18：长录音期间只走 Poll，editable 停在开录前必然过期；
        // Poll 报确知普通必须刷新真值，交付后立刻再长按不被判过期。
        let (mut router, session) = router_with("Notepad.exe");
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(30)) {
            router.sessions.get_mut(&session).unwrap().editable = Some(past);
        }
        assert!(!router.mouse_gate_eligible(session));
        let _ = router.handle(ClientMessage::Poll {
            session,
            grade: FieldGrade::Ordinary,
            generation: 1,
        });
        assert!(router.mouse_gate_eligible(session));
        // Unknown 不刷新：真值过期后报未知，门控照旧关。
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(30)) {
            router.sessions.get_mut(&session).unwrap().editable = Some(past);
        }
        let _ = router.handle(ClientMessage::Poll {
            session,
            grade: FieldGrade::Unknown,
            generation: 1,
        });
        assert!(!router.mouse_gate_eligible(session));
        // 跨代次 Poll Ordinary 不刷新：新字段的普通证据不能给旧
        // 字段延寿，也不能凭一拍 Poll 就让新字段立刻可触发，
        // 等 SyncMode 同代次确认。
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(30)) {
            router.sessions.get_mut(&session).unwrap().editable = Some(past);
        }
        let _ = router.handle(ClientMessage::Poll {
            session,
            grade: FieldGrade::Ordinary,
            generation: 2,
        });
        assert!(
            !router.mouse_gate_eligible(session),
            "generation-changed Poll must not refresh editable"
        );
    }

    #[test]
    fn retrigger_is_cancelled_when_field_generation_changes() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};

        // Finishing 期间记下的再触发绑定旧代次；字段换代次的
        // Poll 一到必须清掉，交付后不许在新字段开录。
        let (mut router, session) = router_with("chrome.exe");
        router.note_retrigger(session, VoiceTrigger::Keyboard, None);
        assert!(router.voice_retrigger.is_some());
        let _ = router.handle(ClientMessage::Poll {
            session,
            grade: FieldGrade::Ordinary,
            generation: 2,
        });
        assert!(
            router.voice_retrigger.is_none(),
            "generation change must cancel pending retrigger"
        );
    }

    #[test]
    fn unknown_grade_report_drops_late_voice_text_on_poll_and_sync() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade, ServerMessage};

        // 探针查不到作用域 / 字段失效都报 Unknown：录音中这一拍
        // Poll 或 SyncMode 必须先作废，待上屏迟到文本不交付。
        // 旧逻辑只认 Private 与代次变化，Unknown 同代次会放行交付。
        let (mut router, session) = router_with("chrome.exe");
        router.voice_pending = Some((session, "迟到文本".to_owned(), Instant::now()));
        let reply = router.handle(ClientMessage::Poll {
            session,
            grade: FieldGrade::Unknown,
            generation: 1,
        });
        let Some(ServerMessage::Update { commit, .. }) = reply else {
            panic!("Poll 应回 Update：{reply:?}");
        };
        assert_eq!(commit, None, "未知等级迟到文本不该交付");
        assert!(router.voice_pending.is_none());

        let (mut router, session) = router_with("chrome.exe");
        router.voice_pending = Some((session, "迟到文本".to_owned(), Instant::now()));
        router.voice_prefix = Some((session, "ni".to_owned()));
        let _ = router.handle(ClientMessage::SyncMode {
            session,
            editable: false,
            grade: FieldGrade::Unknown,
            generation: 1,
        });
        assert!(router.voice_pending.is_none());
        assert!(router.voice_prefix.is_none());
        assert!(!router.voice_delivery_allowed(session));
    }

    #[test]
    fn bound_generation_mismatch_rejects_final_even_if_new_field_ordinary() {
        // 开录绑定代次 1；字段切到另一个普通字段（代次 2）后，
        // 哪怕新字段确知普通、标记新鲜，交付守卫也必须拒绝——
        // 不靠作废时序，Final 本身过不了绑定复核。
        let (mut router, session) = router_with("chrome.exe");
        router.voice_field = Some((session, 1));
        assert!(router.voice_delivery_allowed(session));
        router.sessions.get_mut(&session).unwrap().generation = 2;
        assert!(!router.voice_delivery_allowed(session));
        // 待上屏取走同样拒绝并整份丢弃。
        router.voice_pending = Some((session, "迟到文本".to_owned(), Instant::now()));
        assert_eq!(router.take_voice_pending(session), None);
        assert!(router.voice_pending.is_none());
    }

    #[test]
    fn sync_mode_generation_change_drops_late_voice_text() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};

        // 非录音拍的 SyncMode 先报新字段代次：待上屏文本当场作废，
        // 下一拍 Poll 也取不到。
        let (mut router, session) = router_with("chrome.exe");
        router.voice_pending = Some((session, "迟到文本".to_owned(), Instant::now()));
        let _ = router.handle(ClientMessage::SyncMode {
            session,
            editable: true,
            grade: FieldGrade::Ordinary,
            generation: 2,
        });
        assert!(router.voice_pending.is_none());
    }

    #[test]
    fn unknown_field_starts_neither_trigger_and_never_delivers() {
        // 开会话后还没报过可编辑（未知）：双触发都不开、交付不放行
        let (mut router, session) = router_with("Notepad.exe");
        router.sessions.get_mut(&session).unwrap().editable = None;
        assert!(!router.mouse_gate_eligible(session));
        assert!(!router.voice_delivery_allowed(session));
        for source in [VoiceTrigger::Keyboard, VoiceTrigger::Mouse] {
            router.handle_voice_key(session, true, None, false, source);
            assert!(!router.voice_active(), "{source:?}");
        }
        // 排除宿主即使带着新鲜真值，交付也不放行（旧守卫漏了这一项）
        let (router, session) = router_with("explorer.exe");
        assert!(!router.voice_delivery_allowed(session));
    }

    #[test]
    fn async_failed_segment_sets_notice_and_private_stays_silent() {
        // 普通字段开录后异步 Failed：原因必须转 notice 浮窗，
        // 不能只记状态零反馈（双触发共用 advance_voice）。
        for source in [VoiceTrigger::Keyboard, VoiceTrigger::Mouse] {
            let (mut router, session) = router_with("chrome.exe");
            router.voice.set_transcriber(Box::new(ErrorTranscriber));
            router.voice.set_recorder(Box::new(OkRecorder));
            router.handle_voice_key(session, true, None, false, source);
            assert!(router.voice_active(), "{source:?} 应先开录");
            assert!(router.voice_notice.is_none(), "{source:?}");
            router.advance_voice();
            assert!(!router.voice_active(), "{source:?}");
            let (owner, generation, notice, until) = router
                .voice_notice
                .clone()
                .unwrap_or_else(|| panic!("{source:?} Failed 应置原因 notice"));
            assert_eq!(
                (owner, generation),
                (session, 1),
                "{source:?} 绑定原会话代次"
            );
            assert!(!notice.is_empty(), "{source:?}");
            assert!(until > Instant::now(), "{source:?} notice 应未过期");
        }
        // 私密 / Unknown：不开录、无提示（负例不回归）。
        for grade in [
            qingjian_platform::protocol::FieldGrade::Private,
            qingjian_platform::protocol::FieldGrade::Unknown,
        ] {
            let (mut router, session) = router_with("chrome.exe");
            router.voice.set_transcriber(Box::new(ErrorTranscriber));
            router.voice.set_recorder(Box::new(OkRecorder));
            router.sessions.get_mut(&session).unwrap().grade = grade;
            for source in [VoiceTrigger::Keyboard, VoiceTrigger::Mouse] {
                router.handle_voice_key(session, true, None, false, source);
                router.advance_voice();
                assert!(!router.voice_active(), "{grade:?} {source:?}");
                assert!(router.voice_notice.is_none(), "{grade:?} {source:?}");
            }
        }
    }

    /// 普通字段异步失败后已显示原因提示的路由器（绑定 gen1）。
    fn router_with_shown_notice() -> (Router, SessionId) {
        let (mut router, session) = router_with("chrome.exe");
        router.voice.set_transcriber(Box::new(ErrorTranscriber));
        router.voice.set_recorder(Box::new(OkRecorder));
        let rect = ScreenRect {
            left: 100,
            top: 100,
            right: 100,
            bottom: 120,
        };
        router.handle_voice_key(session, true, Some(rect), false, VoiceTrigger::Keyboard);
        assert!(router.voice_active());
        router.advance_voice();
        assert!(router.voice_notice.is_some());
        // 锚点等待结束即显示（真机靠补发 / 超时，测试直接清等待）。
        router.voice_prompt_anchor_wait = None;
        router.refresh_voice_prompt();
        assert!(router.voice_prompt_shown.is_some(), "提示应已显示");
        (router, session)
    }

    #[test]
    fn recorder_error_injection_sets_bound_notice() {
        // 实际 recorder Error（异步事件）与同步 start Err：
        // 都必须转绑定原会话代次的原因提示，不零反馈。
        for source in [VoiceTrigger::Keyboard, VoiceTrigger::Mouse] {
            let (mut router, session) = router_with("chrome.exe");
            router.voice.set_recorder(Box::new(ErrorRecorder));
            router.handle_voice_key(session, true, None, false, source);
            assert!(router.voice_active(), "{source:?} 应先开录");
            router.advance_voice();
            assert!(!router.voice_active(), "{source:?}");
            let (owner, generation, notice, _) = router
                .voice_notice
                .clone()
                .expect("recorder Error 应置提示");
            assert_eq!((owner, generation), (session, 1), "{source:?}");
            assert!(notice.contains("麦克风被占用"), "{source:?} {notice}");
        }
        let (mut router, session) = router_with("chrome.exe");
        router.voice.set_recorder(Box::new(StartFailRecorder));
        router.handle_voice_key(session, true, None, false, VoiceTrigger::Keyboard);
        assert!(!router.voice_active());
        let (owner, generation, notice, _) =
            router.voice_notice.clone().expect("start Err 应置提示");
        assert_eq!((owner, generation), (session, 1));
        assert!(notice.contains("没有录音设备"), "{notice}");
    }

    #[test]
    fn shown_notice_clears_on_private_unknown_and_new_generation() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};
        // 已显示后切 Private / Unknown / 新代次普通：提示当场清、浮窗收。
        for (grade, generation) in [
            (FieldGrade::Private, 1),
            (FieldGrade::Unknown, 1),
            (FieldGrade::Ordinary, 2),
        ] {
            let (mut router, session) = router_with_shown_notice();
            let _ = router.handle(ClientMessage::SyncMode {
                session,
                editable: grade == FieldGrade::Ordinary,
                grade,
                generation,
            });
            assert!(router.voice_notice.is_none(), "{grade:?}/{generation}");
            assert!(
                router.voice_prompt_shown.is_none(),
                "{grade:?}/{generation}"
            );
        }
        // 同代次普通重复上报：提示保留到过期，不误清。
        let (mut router, session) = router_with_shown_notice();
        let _ = router.handle(ClientMessage::SyncMode {
            session,
            editable: true,
            grade: FieldGrade::Ordinary,
            generation: 1,
        });
        assert!(router.voice_notice.is_some());
        assert!(router.voice_prompt_shown.is_some());
    }

    #[test]
    fn shown_notice_clears_on_focus_loss_close_and_other_app() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};
        // 失焦（Commit）/ 会话关闭：提示清、浮窗收。
        let (mut router, session) = router_with_shown_notice();
        let _ = router.handle(ClientMessage::Commit { session });
        assert!(router.voice_notice.is_none());
        assert!(router.voice_prompt_shown.is_none());
        let (mut router, session) = router_with_shown_notice();
        let _ = router.handle(ClientMessage::CloseSession { session });
        assert!(router.voice_notice.is_none());
        assert!(router.voice_prompt_shown.is_none());
        // 私密翻转（Privacy 消息）：提示清。
        let (mut router, session) = router_with_shown_notice();
        let _ = router.handle(ClientMessage::Privacy {
            session,
            private: true,
        });
        assert!(router.voice_notice.is_none());
        assert!(router.voice_prompt_shown.is_none());
        // 切其他应用：另一会话普通 SyncMode 抢占模式会话，旧提示清。
        let (mut router, session) = router_with_shown_notice();
        let other = SessionId(2);
        router.sessions.insert(
            other,
            super::super::session::SessionInfo {
                app: Some("Notepad.exe".to_owned()),
                private: false,
                english: None,
                vietnamese: None,
                editable: Some(Instant::now()),
                editable_false_streak: 0,
                protocol: 0,
                grade: FieldGrade::Ordinary,
                generation: 1,
            },
        );
        let _ = router.handle(ClientMessage::SyncMode {
            session: other,
            editable: true,
            grade: FieldGrade::Ordinary,
            generation: 1,
        });
        assert_eq!(router.mode_session, Some(other));
        assert!(router.voice_notice.is_none());
        assert!(router.voice_prompt_shown.is_none());
        let _ = session;
    }

    #[test]
    fn late_anchor_and_quick_retrigger_do_not_revive_notice() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};
        let rect = ScreenRect {
            left: 300,
            top: 300,
            right: 300,
            bottom: 320,
        };
        // 切新代次后迟到锚点补发：不重摆旧提示、不挪锚点。
        let (mut router, session) = router_with_shown_notice();
        let shown_rect = router.voice_prompt_rect;
        let _ = router.handle(ClientMessage::SyncMode {
            session,
            editable: true,
            grade: FieldGrade::Ordinary,
            generation: 2,
        });
        assert!(router.voice_notice.is_none());
        router.handle_voice_key(session, true, Some(rect), true, VoiceTrigger::Keyboard);
        assert!(router.voice_notice.is_none());
        assert!(router.voice_prompt_shown.is_none());
        assert_ne!(router.voice_prompt_rect, Some(rect));
        let _ = shown_rect;
        // 别会话的迟到锚点不挪本会话提示锚点、不清等待。
        let (mut router, _session) = router_with_shown_notice();
        router.voice_prompt_anchor_wait = Some(Instant::now());
        let before = router.voice_prompt_rect;
        router.handle_voice_key(SessionId(9), true, Some(rect), true, VoiceTrigger::Keyboard);
        assert_eq!(router.voice_prompt_rect, before);
        assert!(router.voice_prompt_anchor_wait.is_some());
        assert!(router.voice_notice.is_some());
        // 快速再次长按：旧提示清，新段开录不遗留。
        let (mut router, session) = router_with_shown_notice();
        router.voice.set_transcriber(Box::new(AvailableTranscriber));
        router.handle_voice_key(session, true, Some(rect), false, VoiceTrigger::Keyboard);
        assert!(router.voice_active());
        assert!(router.voice_notice.is_none());
        // 快速再按被私密拒绝：旧提示不遗留、无新提示。
        let (mut router, session) = router_with_shown_notice();
        router.sessions.get_mut(&session).unwrap().grade = FieldGrade::Private;
        router.handle_voice_key(session, true, Some(rect), false, VoiceTrigger::Keyboard);
        assert!(!router.voice_active());
        assert!(router.voice_notice.is_none());
        assert!(router.voice_prompt_shown.is_none());
    }

    #[test]
    fn foreground_left_only_on_real_switch() {
        assert!(foreground_left(10, 20, 99));
        assert!(!foreground_left(10, 10, 99));
        assert!(!foreground_left(0, 20, 99));
        assert!(!foreground_left(10, 0, 99));
        assert!(!foreground_left(10, 99, 99));
    }

    // ---- B18 原子触发：按下同条携带等级 / 代次有序落报 ----

    fn voice_key_msg(
        session: SessionId,
        grade: Option<qingjian_platform::protocol::FieldGrade>,
        generation: Option<u64>,
    ) -> qingjian_platform::protocol::ClientMessage {
        qingjian_platform::protocol::ClientMessage::VoiceKey {
            session,
            down: true,
            rect: None,
            anchor_only: false,
            grade,
            generation,
        }
    }

    #[test]
    fn atomic_latest_ordinary_overrides_stale_unknown_and_starts() {
        use qingjian_platform::protocol::FieldGrade;
        // 冷点击：Server 已存 Unknown gen3、真值过期、模式
        // 会话没跟上；DLL 按下原子带 Ordinary gen4，必须
        // 先落报再判，开录且绑定 gen4（双触发中键盘路；
        // 鼠标路落报后门控同判）。
        let (mut router, session) = router_with("chrome.exe");
        {
            let info = router.sessions.get_mut(&session).unwrap();
            info.grade = FieldGrade::Unknown;
            info.generation = 3;
            info.editable = Instant::now().checked_sub(Duration::from_secs(2));
            info.protocol = 15;
        }
        router.mode_session = None;
        router.ime_active = false;
        assert!(!router.mouse_gate_eligible(session));
        let _ = router.handle(voice_key_msg(session, Some(FieldGrade::Ordinary), Some(4)));
        // 开录尝试必须到达：有采集端点则录音中，无端点
        // （CI runner / VM）recorder 起不来置原因 notice，
        // 两者都证明原子落报过了门控；无 notice 又没录
        // 才是 B18 冷点击的落后拒绝。代次绑定只在真开
        // 录时记，无端点时不冒充录音成功。
        assert!(
            router.voice_active() || router.voice_notice.is_some(),
            "原子 Ordinary 应开录或置原因 notice"
        );
        if router.voice_active() {
            assert_eq!(router.voice_field, Some((session, 4)));
        }
        assert_eq!(router.sessions.get(&session).unwrap().generation, 4);
        assert_eq!(router.mode_session, Some(session));
    }

    #[test]
    fn atomic_new_private_or_unknown_overrides_stale_ordinary() {
        use qingjian_platform::protocol::FieldGrade;
        // 旧 Ordinary 不能盖新私密 / 未知：原子落报非普通
        // 后双触发都不开，交付守卫同步关。
        for grade in [FieldGrade::Private, FieldGrade::Unknown] {
            let (mut router, session) = router_with("chrome.exe");
            router.sessions.get_mut(&session).unwrap().protocol = 15;
            assert!(router.voice_delivery_allowed(session));
            let _ = router.handle(voice_key_msg(session, Some(grade), Some(2)));
            assert!(!router.voice_active(), "{grade:?}");
            assert!(!router.voice_delivery_allowed(session), "{grade:?}");
            assert!(!router.mouse_gate_eligible(session), "{grade:?}");
            let (_, reject) = router.field_class_reason(session, Some(EDITABLE_PRESS_FRESH));
            assert!(reject.is_some(), "{grade:?}");
        }
    }

    #[test]
    fn atomic_generation_change_drops_pending_and_rebinds() {
        use qingjian_platform::protocol::FieldGrade;
        // 同字段切代次：待上屏迟到文本先作废，新段绑定新代次。
        let (mut router, session) = router_with("chrome.exe");
        router.sessions.get_mut(&session).unwrap().protocol = 15;
        router.voice_pending = Some((session, "迟到文本".to_owned(), Instant::now()));
        let _ = router.handle(voice_key_msg(session, Some(FieldGrade::Ordinary), Some(2)));
        assert!(router.voice_pending.is_none());
        assert!(router.voice_active() || router.voice_notice.is_some());
        if router.voice_active() {
            assert_eq!(router.voice_field, Some((session, 2)));
        }
    }

    #[test]
    fn atomic_report_from_old_protocol_or_anchor_does_not_bypass() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};
        // 旧协议伪造 Ordinary 不落报；锚点补发带等级也不
        // 落报、不开录。老 DLL 无字段走已存值门控（此处
        // 已存 Unknown，拒绝）。
        let (mut router, session) = router_with("chrome.exe");
        {
            let info = router.sessions.get_mut(&session).unwrap();
            info.grade = FieldGrade::Unknown;
            info.generation = 3;
            info.protocol = 14;
        }
        let _ = router.handle(voice_key_msg(session, Some(FieldGrade::Ordinary), Some(4)));
        assert!(!router.voice_active());
        assert_eq!(
            router.sessions.get(&session).unwrap().grade,
            FieldGrade::Unknown
        );
        router.sessions.get_mut(&session).unwrap().protocol = 15;
        let _ = router.handle(ClientMessage::VoiceKey {
            session,
            down: true,
            rect: None,
            anchor_only: true,
            grade: Some(FieldGrade::Ordinary),
            generation: Some(4),
        });
        assert!(!router.voice_active());
        let _ = router.handle(voice_key_msg(session, None, None));
        assert!(!router.voice_active());
    }

    #[test]
    fn atomic_after_disconnect_reset_does_not_start() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};
        // 断连 / 关会话后原子按下无会话可落：不复活、不开录；
        // 代次 0 同样不认。
        let (mut router, session) = router_with("chrome.exe");
        router.sessions.get_mut(&session).unwrap().protocol = 15;
        let _ = router.handle(ClientMessage::CloseSession { session });
        let _ = router.handle(voice_key_msg(session, Some(FieldGrade::Ordinary), Some(4)));
        assert!(!router.voice_active());
        let (mut router, session) = router_with("chrome.exe");
        {
            let info = router.sessions.get_mut(&session).unwrap();
            info.grade = FieldGrade::Unknown;
            info.protocol = 15;
        }
        let _ = router.handle(voice_key_msg(session, Some(FieldGrade::Ordinary), Some(0)));
        assert!(!router.voice_active());
    }

    #[test]
    fn atomic_invalid_report_never_triggers_on_stale_fresh_ordinary() {
        use qingjian_platform::protocol::FieldGrade;
        // v15 安全回归：已存新鲜 Ordinary 时，无效原子报
        // （代次 0 / 缺失 / 半缺失）不能沿旧值开录，
        // 也不刷新真值。旧测试先把已存改 Unknown，
        // 盖不住这条。
        for (grade, generation) in [
            (Some(FieldGrade::Ordinary), Some(0)),
            (None, None),
            (Some(FieldGrade::Ordinary), None),
            (None, Some(2)),
        ] {
            let (mut router, session) = router_with("chrome.exe");
            router.sessions.get_mut(&session).unwrap().protocol = 15;
            assert!(router.voice_delivery_allowed(session));
            let editable_before = router.sessions.get(&session).unwrap().editable;
            let _ = router.handle(voice_key_msg(session, grade, generation));
            assert!(!router.voice_active(), "{grade:?}/{generation:?}");
            assert!(router.voice_notice.is_none(), "{grade:?}/{generation:?}");
            let info = router.sessions.get(&session).unwrap();
            assert_eq!((info.grade, info.generation), (FieldGrade::Ordinary, 1));
            assert_eq!(info.editable, editable_before, "无效报不刷新真值");
        }
    }

    #[test]
    fn atomic_stale_or_conflicting_generation_never_revives_ordinary() {
        use qingjian_platform::protocol::FieldGrade;
        // 已存更新的私密 / 未知：倒退代次的旧 Ordinary、
        // 同代次升级 Ordinary 都不认、不开录、不改已存。
        for (stored, stored_gen, grade, generation) in [
            (FieldGrade::Private, 4, FieldGrade::Ordinary, 3),
            (FieldGrade::Unknown, 4, FieldGrade::Ordinary, 3),
            (FieldGrade::Private, 4, FieldGrade::Ordinary, 4),
            (FieldGrade::Unknown, 4, FieldGrade::Ordinary, 4),
            (FieldGrade::Private, 4, FieldGrade::Unknown, 4),
        ] {
            let (mut router, session) = router_with("chrome.exe");
            {
                let info = router.sessions.get_mut(&session).unwrap();
                info.grade = stored;
                info.generation = stored_gen;
                info.protocol = 15;
            }
            let _ = router.handle(voice_key_msg(session, Some(grade), Some(generation)));
            assert!(!router.voice_active(), "{stored:?} {grade:?}/{generation}");
            let info = router.sessions.get(&session).unwrap();
            assert_eq!((info.grade, info.generation), (stored, stored_gen));
            assert!(!router.voice_delivery_allowed(session));
        }
        // 同代次降级认：Ordinary gen1 + Private gen1 立刻关。
        let (mut router, session) = router_with("chrome.exe");
        router.sessions.get_mut(&session).unwrap().protocol = 15;
        let _ = router.handle(voice_key_msg(session, Some(FieldGrade::Private), Some(1)));
        assert!(!router.voice_active());
        assert_eq!(
            router.sessions.get(&session).unwrap().grade,
            FieldGrade::Private
        );
        assert!(!router.voice_delivery_allowed(session));
        // 纯函数矩阵：首报 / 前进认，0 / 倒退不认。
        assert!(atomic_report_accepted(
            FieldGrade::Unknown,
            0,
            FieldGrade::Ordinary,
            1
        ));
        assert!(atomic_report_accepted(
            FieldGrade::Private,
            4,
            FieldGrade::Ordinary,
            5
        ));
        assert!(!atomic_report_accepted(
            FieldGrade::Ordinary,
            1,
            FieldGrade::Ordinary,
            0
        ));
        assert!(!atomic_report_accepted(
            FieldGrade::Private,
            4,
            FieldGrade::Ordinary,
            4
        ));
    }

    #[test]
    fn atomic_old_protocol_forged_fields_never_trigger() {
        use qingjian_platform::protocol::FieldGrade;
        // 旧协议会话带字段（伪造 / 半缺失）：哪怕已存
        // 新鲜 Ordinary 也禁止本次触发；旧协议无字段
        // 才走已存值门控（老 DLL 兼容）。
        for (grade, generation) in [
            (Some(FieldGrade::Ordinary), Some(2)),
            (Some(FieldGrade::Ordinary), None),
            (None, Some(2)),
        ] {
            let (mut router, session) = router_with("chrome.exe");
            router.sessions.get_mut(&session).unwrap().protocol = 14;
            let _ = router.handle(voice_key_msg(session, grade, generation));
            assert!(!router.voice_active(), "{grade:?}/{generation:?}");
            assert_eq!(router.sessions.get(&session).unwrap().generation, 1);
        }
    }

    #[test]
    fn atomic_up_and_anchor_do_not_start_or_regrade() {
        use qingjian_platform::protocol::{ClientMessage, FieldGrade};
        // 松开带字段不落报不开录；锚点补发带新私密也
        // 不改已存等级（锚点只换浮窗位置）。
        let (mut router, session) = router_with("chrome.exe");
        router.sessions.get_mut(&session).unwrap().protocol = 15;
        for (down, anchor_only) in [(false, false), (true, true)] {
            let _ = router.handle(ClientMessage::VoiceKey {
                session,
                down,
                rect: None,
                anchor_only,
                grade: Some(FieldGrade::Private),
                generation: Some(9),
            });
            assert!(!router.voice_active(), "down={down} anchor={anchor_only}");
            let info = router.sessions.get(&session).unwrap();
            assert_eq!((info.grade, info.generation), (FieldGrade::Ordinary, 1));
        }
    }

    #[test]
    fn field_reject_reasons_are_precise() {
        use qingjian_platform::protocol::FieldGrade;
        let (router, session) = router_with("chrome.exe");
        let base = router.sessions.get(&session).unwrap().clone();
        let fresh = Some(EDITABLE_PRESS_FRESH);
        assert_eq!(
            classify_field_reason(None, fresh, false, false).1,
            Some(FieldReject::NoSession)
        );
        let mut info = base.clone();
        info.grade = FieldGrade::Unknown;
        assert_eq!(
            classify_field_reason(Some(&info), fresh, false, false).1,
            Some(FieldReject::UnknownGrade)
        );
        info.grade = FieldGrade::Private;
        assert_eq!(
            classify_field_reason(Some(&info), fresh, false, false).1,
            Some(FieldReject::PrivateGrade)
        );
        info = base.clone();
        info.editable = None;
        assert_eq!(
            classify_field_reason(Some(&info), fresh, false, false).1,
            Some(FieldReject::NeverEditable)
        );
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(2)) {
            info = base;
            info.editable = Some(past);
            assert_eq!(
                classify_field_reason(Some(&info), fresh, false, false).1,
                Some(FieldReject::StaleEditable)
            );
        }
    }
}
