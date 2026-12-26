//! 中 / 英模式：全局一份，存在 Server 那边，所有应用共用。
//! 用户在这里切了就报给 Server（[`TextService_Impl::set_english_mode`]）；激活、得到焦点和每隔几拍的轮询
//! 向 Server 取当前模式跟上（[`TextService_Impl::sync_mode_from_server`]）。切模式先把组着的内容落定；
//! 指示器走语言栏按钮 + 转换模式 compartment；用户点任务栏中 / 英走按钮的点击，转换模式被别人改了由
//! compartment 回调反向同步（只认前台线程）。
//! 切换键与内置英文模式开关由 Server 经协议下发（[`TextService_Impl::apply_input_settings`]），DLL 不读配置文件。

use std::time::Instant;

use windows::Win32::UI::TextServices::{ITfContext, ITfKeystrokeMgr, ITfLangBarItemMgr};
use windows::core::Interface;

use qingjian_platform::SwitchKeys;
use qingjian_platform::protocol::{FieldGrade, InputSettings};

use super::TextService_Impl;
use crate::com::key::preserved;
use crate::com::log::log;
use crate::com::mode::{self, ModeButton, sink};

/// 激活后、得到焦点后多久内忽略系统写回的转换模式：msctf 在 TIP 激活后约 200–300 ms 会把 profile 存的
/// 转换模式写回 compartment，应用刚拿到焦点时也可能写回；不忽略的话它会被当成用户操作、改掉全局模式。
pub(super) const CONVERSION_RESTORE_GUARD: std::time::Duration =
    std::time::Duration::from_millis(1200);

thread_local! {
    /// 字段代次：(上下文裸指针, 字段身份, 等级, 代次)。上下文、
    /// 同上下文内的字段身份（探针按作用域跨度算）或等级任一变
    /// 就递增，服务端见代次变化作废录音，迟到文本不落进下一个
    /// 字段——普通框切到另一个普通框同样作废，不只切私密框。
    static FIELD_GENERATION: std::cell::Cell<(isize, u64, FieldGrade, u64)> =
        const { std::cell::Cell::new((0, 0, FieldGrade::Unknown, 0)) };
}

fn field_generation(context_raw: isize, identity: u64, grade: FieldGrade) -> u64 {
    FIELD_GENERATION.with(|slot| {
        let (raw, prev_identity, prev_grade, generation) = slot.get();
        if raw == context_raw && prev_identity == identity && prev_grade == grade {
            generation.max(1)
        } else {
            let next = generation + 1;
            slot.set((context_raw, identity, grade, next));
            next
        }
    })
}

/// 探针结论 -> 上报等级（纯判定，测试直接测它）。
///
/// 确知普通才报普通；不支持作用域属性只在调用方已确认前台、
/// 上下文在、键盘未禁、非已知私密、探针时有选区这些受控条件
/// 下按普通兼容（记事本一类，真密码框有禁键盘 compartment
/// 在调用方先拦）；未知与没探针一律未知。探针过期非组句时
/// 同样未知；组句中信最后一次结论——组句不结束字段就换不了，
/// 但结论本身是未知 / 私密时组句也不放行，不再强制普通。
fn grade_from_probe(
    outcome: Option<crate::com::edit::ScopeProbe>,
    fresh: bool,
    composing: bool,
) -> FieldGrade {
    use crate::com::edit::ScopeProbe;
    if !fresh && !composing {
        return FieldGrade::Unknown;
    }
    match outcome {
        Some(ScopeProbe::Private) => FieldGrade::Private,
        Some(ScopeProbe::Ordinary | ScopeProbe::Unsupported) => FieldGrade::Ordinary,
        Some(ScopeProbe::Unknown) | None => FieldGrade::Unknown,
    }
}

impl TextService_Impl {
    /// 应用中英模式的两项设置：激活时与配置变更时都走这里。
    ///
    /// 内置英文模式开关在运行中翻转时，语言栏的中 / 英按钮与转换模式回调跟着登记 / 撤掉（激活时由 `Activate`
    /// 自己按开关登记，这里只管激活之后的变化），设置窗口改完不用切走再切回输入法。
    pub(super) fn apply_mode_settings(&self, english_mode: bool, switch_keys: SwitchKeys) {
        let was_enabled = self.mode_state.enabled();
        let third = self
            .input_settings
            .get()
            .map_or(qingjian_platform::ThirdInputMethod::Off, |input| {
                input.double_shift_input
            });
        self.mode_state
            .set_settings(english_mode, switch_keys, third);
        // 关掉内置英文模式时立刻回中文，别停在一个再也切不回去的英文状态（Server 那份也跟着回中文）。
        if !english_mode && self.mode_state.english() {
            self.mode_state.set_english(false);
            self.refresh_mode_indicator();
        }
        if was_enabled != english_mode && self.is_active() {
            if english_mode {
                log("打开了内置英文模式：登记中 / 英按钮");
                self.add_lang_bar_item();
                self.advise_mode_sinks();
            } else {
                log("关掉了内置英文模式：撤掉中 / 英按钮");
                self.unadvise_mode_sinks();
                self.remove_lang_bar_item();
            }
        }
        self.sync_switch_preserved_key(switch_keys.ctrl_alt_space);
    }

    /// `Activate` 是否已经走完（[`super::ACTIVE`] 在它末尾才设）。
    fn is_active(&self) -> bool {
        super::ACTIVE.with(|active| active.borrow().is_some())
    }

    /// 应用 Server 下发的按键行为设置：`OpenSession` 的回包给一次，之后每一拍 `SyncMode` 也都带着。
    /// 值没变就什么都不做，所以设置窗口改完在下一拍（约 320 ms）生效，不用切走再切回输入法。
    pub(super) fn apply_input_settings(&self, input: InputSettings) {
        crate::com::edit::note_server_protocol(input.server_protocol);
        // Server 说这个会话在语音中（右键长按等非键盘触发也会走这里）：开轮询取最终文本。
        // 只开不清：清理由轮询那拍的 `Update.voice_active` 做，免得同步拍抢先关掉。
        if input.voice_active && !self.shared.voice_active() {
            // 非键盘触发没经过击键 sink，最终文本上屏要用的文档上下文可能还没记
            // （或记的是上一个文档）：取当前焦点文档的顶层上下文补上，
            // 免得右键长按的首句没处落或落进别的文档。
            // 优先用击键 sink 记下的内层上下文（键盘触发量光标用的就是它）：
            // GetTop 的顶层上下文在 Chromium 系里选区常在子上下文，量不到光标。
            // last_context 必须是当前焦点文档的上下文：旧文档的残留
            // （上一个应用 / 上一个字段）拿来上屏会把 Final 落进旧字段，
            // 文档对不上就丢弃，退回当前焦点文档的顶层上下文；
            // 焦点文档都没有就不记，最终文本宁可丢也不落旧处。
            let context = self.focus_document_context();
            if context.is_none() {
                self.shared.set_last_context(None);
            }
            log(&format!(
                "voice active via sync: context={}",
                context.is_some()
            ));
            if let Some(context) = context.clone() {
                self.shared.set_last_context(Some(context));
            }
            self.shared.set_voice_active(true);
            // 浮窗统一贴光标：右键触发时 Server 先把浮窗摆在按下处，
            // 这里量光标矩形补发锚点贴准（量不到就留按下处）。
            if let Some(context) = &context
                && let Err(error) = crate::com::edit::request_voice_anchor(
                    context,
                    self.client_id.get(),
                    self.engine.clone(),
                    self.shared.clone(),
                )
            {
                log(&format!(
                    "requesting the voice anchor session failed: {error}"
                ));
            }
        }
        // DLL 排查日志开关跟随 Server 的 `[general] log_level = "debug"`，缺省关闭不落盘。
        crate::com::log::set_enabled(input.tsf_log);
        // 候选窗画法（字号 / 字重 / 倒排）也只有 Server 知道；系统界面宿主里那扇窗按它重建字体。
        self.shared
            .set_candidate_style(crate::com::candidates::Style::from_settings(&input));
        // 若常驻保留键即将变化，先撤掉组句期动态保留键，避免改绑到同一纯 Ctrl+字母组合时冲突。
        let pronounce = input.pronounce.filter(|combo| combo.modifiers.option);
        let always_on_changing = self.punctuation_combo.get() != input.toggle_punctuation
            || self.traditional_combo.get() != input.toggle_traditional
            || self.predict_combo.get() != input.predict
            || self.pronounce_combo.get() != pronounce;
        if always_on_changing
            && let Some(thread_mgr) = self.thread_mgr.borrow().clone()
            && let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>()
        {
            self.drop_composing_preserved_keys(&keystroke);
        }
        // 获焦可能早于 Activate；与标点键一样，只有登记成功才记住组合，下一拍可补登记。
        self.sync_punctuation_key(input.toggle_punctuation);
        self.sync_traditional_key(input.toggle_traditional);
        if self.predict_combo.get() != input.predict
            && let Some(thread_mgr) = self.thread_mgr.borrow().clone()
            && let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>()
        {
            if let Some(combo) = self.predict_combo.take() {
                preserved::unregister(&keystroke, &preserved::GUID_PREDICT, combo);
            }
            if let Some(combo) = input.predict {
                match preserved::register(
                    &keystroke,
                    self.client_id.get(),
                    &preserved::GUID_PREDICT,
                    combo,
                    "AI 联想（青简）",
                ) {
                    Ok(()) => {
                        self.predict_combo.set(Some(combo));
                        log(&format!("AI 联想快捷键已登记为保留键: {combo}"));
                    }
                    Err(error) => log(&format!("登记 AI 联想快捷键失败: {error}")),
                }
            }
        }
        // 带 Alt 的组合不会进入普通击键 sink，必须登记成保留键；命中后仍只在组句时接管。
        if self.pronounce_combo.get() != pronounce
            && let Some(thread_mgr) = self.thread_mgr.borrow().clone()
            && let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>()
        {
            if let Some(combo) = self.pronounce_combo.take() {
                preserved::unregister(&keystroke, &preserved::GUID_PRONOUNCE, combo);
            }
            if let Some(combo) = pronounce {
                match preserved::register(
                    &keystroke,
                    self.client_id.get(),
                    &preserved::GUID_PRONOUNCE,
                    combo,
                    "朗读当前候选（青简）",
                ) {
                    Ok(()) => {
                        self.pronounce_combo.set(Some(combo));
                        log(&format!("pronounce preserved key registered: {combo}"));
                    }
                    Err(error) => {
                        log(&format!(
                            "pronounce preserved key registration failed: {error}"
                        ));
                    }
                }
            }
        }
        if self.input_settings.replace(Some(input)) == Some(input) {
            if always_on_changing {
                self.sync_composing_preserved_keys();
            }
            return;
        }
        log(&format!(
            "按键行为设置：中英切换键 {}，内置英文模式 {}，Shift 字母进组句 {}，英文候选 {}",
            input.switch_mode.describe(),
            input.english_mode,
            input.shift_letter_compose,
            input.english_candidates
        ));
        self.apply_mode_settings(input.english_mode, input.switch_mode);
        self.sync_composing_preserved_keys();
    }

    /// 简繁组合由 Server 下发，热加载后撤旧键、登记新键。
    fn sync_traditional_key(&self, combo: Option<qingjian_platform::KeyCombo>) {
        if self.traditional_combo.get() == combo {
            return;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>() else {
            return;
        };
        if let Some(old) = self.traditional_combo.take() {
            preserved::unregister_traditional(&keystroke, old);
        }
        if let Some(combo) = combo {
            match preserved::register_traditional(&keystroke, self.client_id.get(), combo) {
                Ok(()) => {
                    self.traditional_combo.set(Some(combo));
                    log(&format!("简繁切换快捷键已登记为保留键: {combo}"));
                }
                Err(error) => log(&format!("登记简繁切换键失败: {error}")),
            }
        }
    }

    /// Ctrl + Alt + Space 是组合键、走 TSF 保留键（与「翻译选中文字」同一套）；没勾就撤掉登记，免得白占着。
    fn sync_switch_preserved_key(&self, want: bool) {
        if want == self.switch_preserved.get() {
            return;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>() else {
            return;
        };
        if want {
            match preserved::register_switch_mode(&keystroke, self.client_id.get()) {
                Ok(()) => {
                    self.switch_preserved.set(true);
                    log("中英切换键 Ctrl + Alt + Space 已登记为保留键");
                }
                Err(error) => log(&format!("登记 Ctrl + Alt + Space 切换键失败: {error}")),
            }
        } else {
            preserved::unregister_switch_mode(&keystroke);
            self.switch_preserved.set(false);
        }
    }

    /// 停用时撤掉 Ctrl + Alt + Space 的保留键登记。
    pub(super) fn drop_switch_preserved_key(&self, keystroke: &ITfKeystrokeMgr) {
        if self.switch_preserved.replace(false) {
            preserved::unregister_switch_mode(keystroke);
        }
    }

    /// 用户在这个应用里切了模式（切换键、语言栏按钮、右键菜单）：改状态、刷指示器，报给 Server 成为全局模式。
    pub(super) fn set_english_mode(&self, english: bool) {
        if self.switch_mode(english) {
            self.refresh_mode_indicator();
            self.report_mode();
        }
    }

    /// 跟上 Server 的全局模式（别的应用切过、点了悬浮状态条）：改状态、刷指示器，不再回报。
    pub(super) fn adopt_mode(&self, english: bool, vietnamese: Option<bool>) {
        let vietnamese = vietnamese.unwrap_or_else(|| self.mode_state.vietnamese());
        if (english != self.mode_state.english() || vietnamese != self.mode_state.vietnamese())
            && self.switch_mode(english)
        {
            if vietnamese && self.mode_state.third_enabled() {
                self.mode_state.set_vietnamese(true);
            }
            self.refresh_mode_indicator();
        }
    }

    /// 这一刻光标在可编辑输入框里：本线程在前台、焦点文档有顶层上下文、
    /// 上下文没禁键盘（空上下文 / 密码框算禁）、不在私密框。桌面空白与
    /// 网页非输入区没有焦点文档或上下文为空，报假，Server 右键门控不开。
    /// 组句中也不例外：探针结论未知时报假，不强制普通。
    pub(super) fn editable_focus(&self) -> bool {
        self.field_grade().0 == FieldGrade::Ordinary
    }

    /// 字段三级 + 代次：私密作用域 / 禁键盘 = Private；确知普通
    /// （作用域列表非空且无私密类）或受控兼容（应用明确不支持
    /// 作用域属性，且前台、上下文在、键盘未禁、非已知私密、
    /// 探针时有选区）= Ordinary；其余（没选区、探针失败 / 过期、
    /// 没上下文、不在前台）= Unknown 不放行。组句中不强制普通：
    /// 按最后一次探针结论判，结论未知 / 没探过照样未知。
    pub(super) fn field_grade(&self) -> (FieldGrade, u64) {
        // 桌面（Explorer）与终端（PowerShell / Windows Terminal 等）也有
        // TSF 上下文、探针查不到作用域会 fail-open 报真，真机表现为
        // 桌面空白 / PowerShell 里右键长按与键盘触发都开录音浮窗。
        // 这些宿主右键是菜单 / 粘贴、没有可上屏的输入框，直接报假。
        if host_excluded_from_voice() || !self.shared.foreground() {
            return (
                FieldGrade::Unknown,
                field_generation(0, 0, FieldGrade::Unknown),
            );
        }
        let Some(context) = self.focus_document_context() else {
            return (
                FieldGrade::Unknown,
                field_generation(0, 0, FieldGrade::Unknown),
            );
        };
        let raw = context.as_raw() as isize;
        let snapshot = crate::com::edit::privacy_probe_snapshot(&context);
        let identity = snapshot.map_or(0, |snapshot| snapshot.identity);
        if self.shared.is_private() || crate::com::context::keyboard_disabled(&context) {
            return (
                FieldGrade::Private,
                field_generation(raw, identity, FieldGrade::Private),
            );
        }
        // 私密判定不能信旧值：同一文档从普通框点进密码 / 无痕框，
        // 起组句时记的 is_private 还是假。现查输入作用域（异步探针），
        // 只认 700 ms 内查过的结论；探针没回来这一拍先报未知，
        // 下一拍（320 ms）探针到了再报，门控晚一拍开、不拿陈旧
        // 判定在私密框开录音。组句中字段换不了，信最后一次结论，
        // 但仍续查刷新（组句结束那拍不拿过期结论放行）。
        // 探针必须提前续查：SyncMode 每 320 ms 一拍、探针新鲜期 700 ms，
        // 若只在过期后重查，节奏必然是「过期报假 → 探针回来报真 →
        // 两拍后再过期报假」，editable 每约 370 ms 真假交替，Server
        // 门控反复开关、右键按下正赶上假值就不触发（真机日志实证）。
        // 查完超过一拍（>300 ms）就续查，本拍仍按现有结论报，探针
        // 在过期前回来刷新时刻，上报不再抖动；探针真查出私密时
        // apply_privacy 会另发 Privacy，Server 立刻作废，不等下一拍。
        // 探针同时算字段身份（作用域跨度）：同上下文切到另一个
        // 字段时身份递增，代次随之变化，旧字段录音即时作废。
        let stale_soon =
            snapshot.is_none_or(|snapshot| snapshot.age > std::time::Duration::from_millis(300));
        if stale_soon
            && let Err(error) = crate::com::edit::request_privacy_probe(
                &context,
                self.client_id.get(),
                self.engine.clone(),
                self.shared.clone(),
            )
        {
            log(&format!("requesting the privacy probe failed: {error}"));
        }
        let fresh =
            snapshot.is_some_and(|snapshot| snapshot.age <= std::time::Duration::from_millis(700));
        let grade = grade_from_probe(
            snapshot.map(|snapshot| snapshot.outcome),
            fresh,
            self.shared.composing(),
        );
        (grade, field_generation(raw, identity, grade))
    }

    /// 当前焦点文档的上下文：优先击键 sink 记下的内层上下文（量光标 /
    /// 查作用域都准），但必须与当前焦点文档同属一个文档管理器，
    /// 对不上（旧文档残留）丢弃退回顶层上下文；没焦点文档为 `None`。
    pub(super) fn focus_document_context(&self) -> Option<ITfContext> {
        let thread_mgr = self.thread_mgr.borrow().clone()?;
        let document = unsafe { thread_mgr.GetFocus().ok()? };
        if let Some(context) = self.shared.last_context()
            && unsafe { context.GetDocumentMgr() }
                .is_ok_and(|mgr| mgr.as_raw() == document.as_raw())
        {
            return Some(context);
        }
        unsafe { document.GetTop().ok() }
    }

    /// 现查当前焦点上下文私密不私密（录音中 Poll 每几拍调）：
    /// 录音途中点进密码 / 无痕框，探针报 `Privacy` 让 Server 作废。
    pub(super) fn probe_current_privacy(&self) {
        let Some(context) = self.focus_document_context() else {
            return;
        };
        if let Err(error) = crate::com::edit::request_privacy_probe(
            &context,
            self.client_id.get(),
            self.engine.clone(),
            self.shared.clone(),
        ) {
            log(&format!("requesting the privacy probe failed: {error}"));
        }
    }

    /// 这个上下文还属不属于当前焦点文档（Final 上屏前复核用）。
    pub(super) fn context_is_focused(&self, context: &ITfContext) -> bool {
        if !self.shared.foreground() {
            return false;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return false;
        };
        let Ok(document) = (unsafe { thread_mgr.GetFocus() }) else {
            return false;
        };
        unsafe { context.GetDocumentMgr() }.is_ok_and(|mgr| mgr.as_raw() == document.as_raw())
    }

    /// 向 Server 取一次全局模式跟上，顺路取回按键行为设置与菜单状态；没连着就什么都不做。
    pub(super) fn sync_mode_from_server(&self) {
        let (grade, generation) = self.field_grade();
        let editable = grade == FieldGrade::Ordinary;
        let reply = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(|client| client.sync_mode(editable, grade, generation));
        match reply {
            Some(Ok(reply)) => {
                self.apply_input_settings(reply.input);
                self.apply_indicator_state(reply.indicator);
                if let Some(english) = reply.english {
                    self.adopt_mode(english, reply.vietnamese);
                }
            }
            Some(Err(error)) => {
                log(&format!("同步中英模式失败，断开，下一键重连: {error}"));
                self.disconnect();
            }
            None => {}
        }
    }

    /// 用户点了任务栏中 / 英、按了系统 Ctrl + Space：只更新按钮，不回写 compartment（在它自己的 `OnChange` 里写会报
    /// 0x8000FFFF），报给 Server。
    fn follow_system_mode(&self, english: bool) {
        if self.switch_mode(english) {
            self.mode_state.notify();
            self.report_mode();
        }
    }

    /// 两条路共用：先把组着的内容原样落定，再改状态。返回是否真的改了。
    ///
    /// 配置关掉了内置英文模式时什么都不做——切换键、语言栏按钮、悬浮状态条、任务栏转换模式四条入口
    /// 都汇到这里，一处拦住就再也进不了英文模式（见 issue #81）。
    fn switch_mode(&self, english: bool) -> bool {
        if !self.mode_state.enabled() {
            if english {
                log("内置英文模式已关闭，忽略切到英文");
            }
            return false;
        }
        self.commit_pending();
        self.mode_state.set_english(english);
        log(if english {
            "切到英文模式"
        } else {
            "切到中文模式"
        });
        true
    }

    /// 语言栏按钮换图标，写转换模式与输入法开关两条 compartment：开关跟着模式走（中文开、英文关），
    /// 系统的 Ctrl + Space 翻的就是它，对上了才能一按就切。
    pub(super) fn refresh_mode_indicator(&self) {
        self.mode_state.notify();
        let english = self.mode_state.english();
        if let Some(thread_mgr) = self.thread_mgr.borrow().as_ref() {
            mode::set_indicator(thread_mgr, self.client_id.get(), english);
            mode::set_keyboard_open(thread_mgr, self.client_id.get(), !english);
        }
    }

    /// 本线程得到 / 失去键盘焦点。失去：先把敲了一半的拼音原样落定。
    ///
    /// 切到别的应用（命令行、终端这类抢焦点的窗口）时 `ITfKeyEventSink::OnSetFocus` 不触发，
    /// 走的是 `ITfThreadFocusSink::OnKillThreadFocus`（见 [`crate::com::focus`]），两条路都进这里。
    /// 那边也落定的原因是：不落定的话拼音留在 Server 缓冲里，切回**同一个**应用时 Server 认作
    /// 同一会话、`ensure_focus` 不清缓冲，接着敲就接在旧拼音后面，候选窗口也一直挂着。
    /// 组句中才真有东西要落定（`commit_pending` 自己会判），没在组句时这条是空转。
    pub(super) fn set_focus(&self, foreground: bool) {
        if !foreground {
            // 按着语音触发键切走：先报松开收尾，别让录音一直开着。
            self.release_voice_key();
            self.commit_pending();
        }
        self.set_thread_focus(foreground);
    }

    /// 本线程得到 / 失去键盘焦点。得到：补连接，跟上全局模式（别的应用里可能刚切过）。
    pub(super) fn set_thread_focus(&self, foreground: bool) {
        if self.shared.foreground() == foreground {
            return;
        }
        self.shared.set_foreground(foreground);
        if !foreground {
            self.shared.clear_injected_shift();
            self.shared.set_private(false);
        }
        if foreground {
            self.conversion_guard_until
                .set(Some(Instant::now() + CONVERSION_RESTORE_GUARD));
        }
        // AdviseKeyEventSink 会在 Activate 尚未准备好 thread_mgr 时同步获焦；连接由 Activate 随后补上。
        if foreground && self.thread_mgr.borrow().is_some() {
            self.ensure_connected();
            self.sync_mode_from_server();
        }
    }

    /// 把用户切出的模式报给 Server，成为全局模式。
    pub(super) fn report_mode(&self) {
        let english = self.mode_state.english();
        let vietnamese = self.mode_state.vietnamese();
        if let Some(client) = self.engine.borrow_mut().as_mut()
            && let Err(error) = client.mode_changed(english, vietnamese)
        {
            log(&format!("上报中英模式失败: {error}"));
        }
    }

    /// 挂上「转换模式」与「输入法开 / 关」的回调。
    pub(super) fn advise_mode_sinks(&self) {
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        *self.mode_sinks.borrow_mut() = sink::advise(&thread_mgr);
    }

    pub(super) fn unadvise_mode_sinks(&self) {
        sink::unadvise(std::mem::take(&mut *self.mode_sinks.borrow_mut()));
    }

    /// 转换模式 compartment 被系统或别的程序改了：读回 `NATIVE` 位，与当前不同才跟着切
    /// （相同是自己那次写触发的，防回环）。
    ///
    /// 模式是全局的，只认前台线程的改动：后台进程（浏览器预启动的进程、刚起还没出窗口的应用）收到的写入
    /// 不是用户操作，跟了就会把所有应用一起切成英文。激活后、得到焦点后的最初一瞬也不算，
    /// 那是 msctf 在把 profile 存的转换模式写回来。
    pub(super) fn sync_from_conversion_mode(&self) {
        if let Some(until) = self.conversion_guard_until.get()
            && Instant::now() < until
        {
            log("ignored conversion mode restored by msctf right after activation or focus");
            return;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(compartment) = mode::conversion_compartment(&thread_mgr) else {
            return;
        };
        let english = mode::is_english(&compartment);
        if english == self.mode_state.english() {
            return;
        }
        if !self.shared.foreground() {
            log(&format!(
                "ignored conversion mode change in a background thread, english={english}"
            ));
            return;
        }
        log(&format!(
            "following conversion mode change in the foreground thread, english={english}"
        ));
        self.follow_system_mode(english);
    }

    /// 系统的「输入法/非输入法切换」（缺省 Ctrl + Space）翻了输入法开关：关 = 英文、开 = 中文，与微软拼音一致。
    /// 这个热键的 Space 被系统截走，按着的 Ctrl 抬起时别再当成单击。
    pub(super) fn sync_from_keyboard_open(&self) {
        self.key_tap.cancel();
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(compartment) = mode::openclose_compartment(&thread_mgr) else {
            return;
        };
        let english = !mode::is_keyboard_open(&compartment);
        if english != self.mode_state.english() {
            log(&format!(
                "输入法开关变了（系统 Ctrl + Space），english={english}"
            ));
            self.follow_system_mode(english);
        }
    }

    pub(super) fn add_lang_bar_item(&self) {
        let button = ModeButton::create(self.mode_state.clone());
        if let Some(thread_mgr) = self.thread_mgr.borrow().as_ref() {
            match thread_mgr.cast::<ITfLangBarItemMgr>() {
                Ok(mgr) => {
                    if let Err(error) = unsafe { mgr.AddItem(&button) } {
                        log(&format!("登记中英指示器失败: {error}"));
                    }
                }
                Err(error) => log(&format!("取语言栏管理器失败: {error}")),
            }
        }
        *self.mode_button.borrow_mut() = Some(button);
    }

    pub(super) fn remove_lang_bar_item(&self) {
        if let Some(button) = self.mode_button.borrow_mut().take()
            && let Some(thread_mgr) = self.thread_mgr.borrow().as_ref()
            && let Ok(mgr) = thread_mgr.cast::<ITfLangBarItemMgr>()
        {
            let _ = unsafe { mgr.RemoveItem(&button) };
        }
    }
}

/// 宿主进程是不是桌面 / 终端类：语音触发在这些宿主里不接管
/// （右键保留原菜单 / 粘贴行为，键盘触发键不吃）。
fn host_excluded_from_voice() -> bool {
    const EXCLUDED: &[&str] = &[
        "explorer.exe",
        "powershell.exe",
        "pwsh.exe",
        "cmd.exe",
        "conhost.exe",
        "openconsole.exe",
        "windowsterminal.exe",
        "wt.exe",
    ];
    crate::com::host_app_name()
        .is_some_and(|name| EXCLUDED.contains(&name.to_ascii_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use windows::core::ComObject;

    use super::super::TextService;
    use super::{FieldGrade, field_generation, grade_from_probe};
    use crate::com::edit::ScopeProbe;

    /// 组句中被切走（点到命令行这类抢焦点的窗口）而 Server 又连不上：本地组句状态也得清掉。
    /// 不清的话 `would_eat` 一直当在组句、功能键全被吃掉，看着就是「输入法停了」。
    /// 连得上时 `commit_pending` 还会把拼音原样落进文档，那条走
    /// `service/document.rs` 与 Server 侧 `focus_leave_commits_raw_pinyin`，不在这里重复。
    #[test]
    fn losing_focus_while_composing_clears_the_local_state() {
        let service: ComObject<TextService> = TextService::new().into();
        service.shared.set_composing(true);
        service.set_focus(false);
        assert!(
            !service.shared.composing(),
            "失焦后不该还当作在组句，否则功能键一直被吃掉"
        );
    }

    #[test]
    fn probe_outcomes_grade_known_ordinary_unsupported_unknown() {
        // 确知普通与受控兼容（不支持作用域）才报普通；未知、
        // 没探针、探针过期一律未知，不把查询失败当正常。
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Ordinary), true, false),
            FieldGrade::Ordinary
        );
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Unsupported), true, false),
            FieldGrade::Ordinary
        );
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Private), true, false),
            FieldGrade::Private
        );
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Unknown), true, false),
            FieldGrade::Unknown
        );
        assert_eq!(grade_from_probe(None, true, false), FieldGrade::Unknown);
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Ordinary), false, false),
            FieldGrade::Unknown,
            "探针过期非组句时不放行"
        );
        // 组句中信最后一次结论，但不强制普通：结论未知 / 没探过
        // 照样未知，私密照样私密。
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Ordinary), false, true),
            FieldGrade::Ordinary
        );
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Unknown), false, true),
            FieldGrade::Unknown
        );
        assert_eq!(grade_from_probe(None, false, true), FieldGrade::Unknown);
        assert_eq!(
            grade_from_probe(Some(ScopeProbe::Private), false, true),
            FieldGrade::Private
        );
    }

    #[test]
    fn same_context_field_identity_change_bumps_generation() {
        // 同一 ITfContext 内普通 A -> 密码 B -> 未知 B -> 普通 C：
        // 身份或等级任一变化代次都递增，旧字段迟到文本随之作废；
        // 同字段同等级代次稳定，不误杀正在录的一段。
        let context = 0x51ab_isize;
        let a = field_generation(context, 1, FieldGrade::Ordinary);
        assert_eq!(field_generation(context, 1, FieldGrade::Ordinary), a);
        let password = field_generation(context, 2, FieldGrade::Private);
        assert_ne!(password, a);
        let unknown = field_generation(context, 2, FieldGrade::Unknown);
        assert_ne!(unknown, password);
        let c = field_generation(context, 3, FieldGrade::Ordinary);
        assert_ne!(c, unknown);
        assert_ne!(c, a, "回到普通等级也不能复用旧字段代次");
        assert_eq!(field_generation(context, 3, FieldGrade::Ordinary), c);
    }
}
