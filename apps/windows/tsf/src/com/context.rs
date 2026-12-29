//! 文档上下文级的开关：TSF 规定键盘类文本服务**必须**看 `GUID_COMPARTMENT_KEYBOARD_DISABLED`（非零 = 所有键原样放行、不组句），
//! 微软 SampleIME 连同 `GUID_COMPARTMENT_EMPTYCONTEXT` 一起查。密码框走的就是这条：微软文档明说密码框应当禁用文本服务
//! （`IS_PASSWORD` 只是标注、不提供保护），Chromium 系浏览器给密码框的上下文设的也是它。对应 macOS 的 Secure Input：直接不组句。

use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED, ITfCompartmentMgr,
    ITfContext,
};
use windows::core::{GUID, Interface};

/// 这个上下文禁了键盘输入（密码框、空上下文）：所有键放行。读不到按没禁。
/// 这条是按键放行口径；语音定级用 [`keyboard_disabled_state`]
/// 的三态口径，读不到不许当没禁放行录音。
pub(crate) fn keyboard_disabled(context: &ITfContext) -> bool {
    keyboard_disabled_state(context).unwrap_or(false)
}

/// 禁键盘三态：`Some(true)` 确知禁用（私密），`Some(false)`
/// 确知没禁，`None` 是 compartment 读不到（语音定级按
/// Unknown 不放行，B01）。compartment 没设过时 `GetValue`
/// 给空值、转不成 `i32`，那是 TSF 的缺省 0，算确知没禁；
/// 只有取 compartment / 取值本身报错才算读不到。
pub(crate) fn keyboard_disabled_state(context: &ITfContext) -> Option<bool> {
    let manager = context.cast::<ITfCompartmentMgr>().ok()?;
    let disabled = flag(&manager, &GUID_COMPARTMENT_KEYBOARD_DISABLED)?;
    let empty = flag(&manager, &GUID_COMPARTMENT_EMPTYCONTEXT)?;
    Some(disabled || empty)
}

/// 上下文 compartment 里的 `DWORD` 非零。没设过按 0，
/// 取 compartment / 取值报错为 `None`（读不到）。
fn flag(manager: &ITfCompartmentMgr, guid: &GUID) -> Option<bool> {
    let compartment = unsafe { manager.GetCompartment(guid) }.ok()?;
    let variant = unsafe { compartment.GetValue() }.ok()?;
    Some(i32::try_from(&variant).map_or(false, |value| value != 0))
}
