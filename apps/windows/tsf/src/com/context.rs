//! 文档上下文级的开关：TSF 规定键盘类文本服务**必须**看 `GUID_COMPARTMENT_KEYBOARD_DISABLED`（非零 = 所有键原样放行、不组句），
//! 微软 SampleIME 连同 `GUID_COMPARTMENT_EMPTYCONTEXT` 一起查。密码框走的就是这条：微软文档明说密码框应当禁用文本服务
//! （`IS_PASSWORD` 只是标注、不提供保护），Chromium 系浏览器给密码框的上下文设的也是它。对应 macOS 的 Secure Input：直接不组句。

use windows::Win32::System::Variant::VT_EMPTY;
use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED, ITfCompartmentMgr,
    ITfContext,
};
use windows::core::{GUID, Interface};

/// 这个上下文禁了键盘输入（密码框、空上下文）：所有键放行。读不到按没禁。
/// 这是按键路径的旧语义（读不到不拦正常组句）；语音作用域缺失证据
/// 不许用它猜，须用 [`keyboard_enabled_known`]。
pub(crate) fn keyboard_disabled(context: &ITfContext) -> bool {
    keyboard_state(context) == Some(true)
}

/// 键盘确知未禁用：两个 compartment 都读得到且为零（没设过是
/// `VT_EMPTY`，按 TSF 语义即零）。任一读不到 / 类型不对都是
/// 「不知道」，返回假——作用域缺失证据（记事本）靠它区分
/// 普通字段与密码框 / 空上下文，不知道就不能当普通。
pub(crate) fn keyboard_enabled_known(context: &ITfContext) -> bool {
    keyboard_state(context) == Some(false)
}

/// 键盘禁用三态：`Some(true)` 禁用、`Some(false)` 确知未禁用、
/// `None` 读不到（管理器 cast / compartment / 值任一步失败）。
fn keyboard_state(context: &ITfContext) -> Option<bool> {
    let manager = context.cast::<ITfCompartmentMgr>().ok()?;
    let disabled = flag(&manager, &GUID_COMPARTMENT_KEYBOARD_DISABLED);
    let empty = flag(&manager, &GUID_COMPARTMENT_EMPTYCONTEXT);
    // 任一确知禁用即禁用，哪怕另一项读不到；两项确知未禁用
    // 才算确知未禁用；其余（读不到且无确知禁用）是不知道。
    if disabled == Some(true) || empty == Some(true) {
        return Some(true);
    }
    match (disabled, empty) {
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// 上下文 compartment 里的 `DWORD` 非零。没设过（`VT_EMPTY`）是零；
/// 读不到 / 类型不对是 `None`（不知道），不按零猜。
fn flag(manager: &ITfCompartmentMgr, guid: &GUID) -> Option<bool> {
    let compartment = unsafe { manager.GetCompartment(guid) }.ok()?;
    let variant = unsafe { compartment.GetValue() }.ok()?;
    // SAFETY: 只在 vt 是 VT_EMPTY 时确认没设过，不读联合体成员。
    if unsafe { variant.Anonymous.Anonymous.vt } == VT_EMPTY {
        return Some(false);
    }
    i32::try_from(&variant).ok().map(|value| value != 0)
}
