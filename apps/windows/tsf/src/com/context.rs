//! 文档上下文级的开关：TSF 规定键盘类文本服务**必须**看 `GUID_COMPARTMENT_KEYBOARD_DISABLED`（非零 = 所有键原样放行、不组句），
//! 微软 SampleIME 连同 `GUID_COMPARTMENT_EMPTYCONTEXT` 一起查。密码框走的就是这条：微软文档明说密码框应当禁用文本服务
//! （`IS_PASSWORD` 只是标注、不提供保护），Chromium 系浏览器给密码框的上下文设的也是它。对应 macOS 的 Secure Input：直接不组句。

use windows::Win32::System::Variant::VT_EMPTY;
use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED, ITfCompartmentMgr,
    ITfContext,
};
use windows::core::{GUID, Interface};

use crate::com::field::aggregate_keyboard_flags;

/// 这个上下文禁了键盘输入（密码框、空上下文）：所有键放行。
/// 任一 flag 确知禁用就透传（另一项读不到不许把已知禁用
/// 丢掉）；两者都读不到 / 一假一读不到时按没禁处理，普通
/// 键盘保持可用（未知只限语音定级，B12）。语音定级用
/// [`keyboard_disabled_state`] 的三态口径，读不到不许当
/// 没禁放行录音。
pub(crate) fn keyboard_disabled(context: &ITfContext) -> bool {
    keyboard_disabled_state(context).unwrap_or(false)
}

/// 禁键盘三态：`Some(true)` 确知禁用（私密），`Some(false)`
/// 确知没禁，`None` 是 compartment 读不到（语音定级按
/// Unknown 不放行，B01）。聚合口径见
/// `aggregate_keyboard_flags`：任一确知真即真、两者确知
/// 假才假、其余未知——旧逻辑两个 `?` 会让一项已知禁用、
/// 另一项读失败时整份变 `None`，再被按键路径当没禁，
/// 已知禁用就丢了。
pub(crate) fn keyboard_disabled_state(context: &ITfContext) -> Option<bool> {
    let manager = context.cast::<ITfCompartmentMgr>().ok()?;
    let disabled = flag(&manager, &GUID_COMPARTMENT_KEYBOARD_DISABLED);
    let empty = flag(&manager, &GUID_COMPARTMENT_EMPTYCONTEXT);
    aggregate_keyboard_flags(disabled, empty)
}

/// 上下文 compartment 里的 `DWORD` 非零。没设过时 `GetValue`
/// 给 `VT_EMPTY`，那是 TSF 的缺省 0，算确知没禁；能转成
/// `i32` 的值按非零判；转不成的其它类型（不是 `VT_EMPTY`
/// 却转不成整数）是读不懂，报 `None` 未知，不能把所有
/// 转换失败都当 `VT_EMPTY` 缺省放行。取 compartment /
/// 取值报错同样是 `None`（读不到）。
fn flag(manager: &ITfCompartmentMgr, guid: &GUID) -> Option<bool> {
    let compartment = unsafe { manager.GetCompartment(guid) }.ok()?;
    let variant = unsafe { compartment.GetValue() }.ok()?;
    // SAFETY: 只读 vt 判类型，不读联合体的值成员。
    let vt = unsafe { variant.Anonymous.Anonymous.vt };
    if vt == VT_EMPTY {
        return Some(false);
    }
    i32::try_from(&variant).ok().map(|value| value != 0)
}
