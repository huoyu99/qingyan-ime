//! 任务栏「中 / 英」图标的右键菜单：在 Server 进程独立的临时线程里建不可见助手窗口弹出，
//! 不在宿主（`explorer.exe` / `InputHost.dll`）UI 线程跑 Win32 模态菜单循环（#1232 / #1219 / #1261），
//! 也不阻塞 Server 工人线程与主 UI 线程。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::thread;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetForegroundWindow, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_CANCELMODE, WM_NULL, WNDCLASSEXW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

use super::StatusEvents;
use super::window_class::WindowClass;
use crate::dispatch::{IndicatorMenu, StatusEvent};

const CLASS_NAME: PCWSTR = w!("QingjianIndicatorMenuHost");
static CLASS: WindowClass = WindowClass::new();

/// 当前弹着菜单的助手窗口句柄；再次右键时发 `WM_CANCELMODE` 关掉旧菜单，避免叠出两层。
static ACTIVE_MENU: AtomicIsize = AtomicIsize::new(0);

const ID_CHINESE: u32 = 1;
const ID_ENGLISH: u32 = 2;
const ID_PUNCTUATION: u32 = 3;
const ID_STATUS_BAR: u32 = 4;
const ID_SETTINGS: u32 = 5;
const ID_DOWNLOAD: u32 = 6;
const ID_SYMBOL_PANEL: u32 = 7;
// ID 8 曾是「旧版设置…」：B07 起用户菜单只露新版设置，旧版仅保留协议应急路径，ID 不复用。

/// 另起一条短命线程在 `menu.point` 弹出右键菜单；点中的项经 `on_status` 发回 Router 工人线程。
pub(super) fn show(menu: IndicatorMenu, on_status: StatusEvents) {
    let old = ACTIVE_MENU.load(Ordering::Acquire);
    if old != 0 {
        let _ = unsafe { PostMessageW(Some(HWND(old as _)), WM_CANCELMODE, WPARAM(0), LPARAM(0)) };
    }
    let spawned = thread::Builder::new()
        .name("qingjian-indicator-menu".to_owned())
        .spawn(move || {
            if let Some(event) = track(&menu) {
                on_status(event);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to spawn indicator menu thread");
    }
}

fn track(state: &IndicatorMenu) -> Option<StatusEvent> {
    if let Err(error) = CLASS.ensure(|| WNDCLASSEXW {
        lpfnWndProc: Some(wndproc),
        hInstance: super::module_handle(),
        lpszClassName: CLASS_NAME,
        ..Default::default()
    }) {
        tracing::warn!(%error, "failed to register indicator menu host class");
        return None;
    }
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS_NAME,
            w!("青简任务栏菜单"),
            WS_POPUP,
            state.point.0,
            state.point.1,
            0,
            0,
            None,
            None,
            Some(super::module_handle()),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(error) => {
            tracing::warn!(%error, "failed to create indicator menu host window");
            return None;
        }
    };
    let raw_hwnd = hwnd.0 as isize;
    let previous = ACTIVE_MENU.swap(raw_hwnd, Ordering::AcqRel);
    if previous != 0 && previous != raw_hwnd {
        let _ = unsafe {
            PostMessageW(
                Some(HWND(previous as _)),
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }

    let chosen = run_popup(hwnd, state);

    let _ = ACTIVE_MENU.compare_exchange(raw_hwnd, 0, Ordering::AcqRel, Ordering::Acquire);
    let _ = unsafe { DestroyWindow(hwnd) };
    chosen
}

/// 菜单项清单（`None` 是分隔线）。只露新版「设置…」：旧版设置不再进用户菜单，
/// 应急回退走协议 `IndicatorCommand::OpenLegacySettings` / 开始菜单，不删旧模块。
fn menu_items(state: &IndicatorMenu) -> Vec<Option<(u32, &'static str, MENU_ITEM_FLAGS)>> {
    let checked = |on: bool| if on { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };
    let english_flags = if state.english_enabled {
        checked(state.english)
    } else {
        MF_GRAYED
    };
    let mut items = vec![
        Some((ID_CHINESE, "中文", checked(!state.english))),
        Some((ID_ENGLISH, "英文", english_flags)),
        None,
        Some((ID_PUNCTUATION, "全角标点", checked(state.full_width))),
        Some((ID_STATUS_BAR, "悬浮状态条", checked(state.status_bar))),
        None,
        Some((ID_SYMBOL_PANEL, "符号面板…", MENU_ITEM_FLAGS(0))),
    ];
    if state.update_available {
        items.push(Some((
            ID_DOWNLOAD,
            "有新版本，前往下载…",
            MENU_ITEM_FLAGS(0),
        )));
    }
    items.push(Some((ID_SETTINGS, "设置…", MENU_ITEM_FLAGS(0))));
    items
}

fn run_popup(owner: HWND, state: &IndicatorMenu) -> Option<StatusEvent> {
    let items = menu_items(state);

    let menu = unsafe { CreatePopupMenu() }.ok()?;
    for item in items {
        let _ = match item {
            Some((id, text, flags)) => unsafe {
                AppendMenuW(menu, MF_STRING | flags, id as usize, &HSTRING::from(text))
            },
            None => unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) },
        };
    }
    // 微软 KB 135788：先设本进程助手窗为前台，再弹菜单，最后投 WM_NULL，确保点菜单外部立即收起。
    // owner 是不可见助手窗，SetForegroundWindow 可能被前台限制拒绝；失败时菜单点外部不收起，
    // 先把返回值与实际前台窗记进日志再定修法，不新增全局钩子、不抢宿主焦点。
    let foreground_set = unsafe { SetForegroundWindow(owner) }.as_bool();
    let owner_is_foreground = unsafe { GetForegroundWindow() } == owner;
    if !foreground_set || !owner_is_foreground {
        tracing::warn!(
            foreground_set,
            owner_is_foreground,
            "indicator menu owner is not foreground; outside click may not dismiss the menu"
        );
    }
    let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
    let id = unsafe { TrackPopupMenuEx(menu, flags.0, state.point.0, state.point.1, owner, None) };
    let _ = unsafe { PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0)) };
    let _ = unsafe { DestroyMenu(menu) };

    map_menu_id(id.0 as u32)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn map_menu_id(id: u32) -> Option<StatusEvent> {
    match id {
        ID_CHINESE => Some(StatusEvent::SetMode { english: false }),
        ID_ENGLISH => Some(StatusEvent::SetMode { english: true }),
        ID_PUNCTUATION => Some(StatusEvent::TogglePunctuation),
        ID_STATUS_BAR => Some(StatusEvent::ToggleStatusBar),
        ID_SETTINGS => Some(StatusEvent::OpenSettings),
        ID_DOWNLOAD => Some(StatusEvent::OpenDownload),
        ID_SYMBOL_PANEL => Some(StatusEvent::OpenSymbolPanel),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_ids_map_to_expected_status_events() {
        assert_eq!(
            map_menu_id(ID_CHINESE),
            Some(StatusEvent::SetMode { english: false })
        );
        assert_eq!(
            map_menu_id(ID_ENGLISH),
            Some(StatusEvent::SetMode { english: true })
        );
        assert_eq!(
            map_menu_id(ID_PUNCTUATION),
            Some(StatusEvent::TogglePunctuation)
        );
        assert_eq!(
            map_menu_id(ID_STATUS_BAR),
            Some(StatusEvent::ToggleStatusBar)
        );
        assert_eq!(
            map_menu_id(ID_SYMBOL_PANEL),
            Some(StatusEvent::OpenSymbolPanel)
        );
        assert_eq!(map_menu_id(ID_SETTINGS), Some(StatusEvent::OpenSettings));
        assert_eq!(map_menu_id(ID_DOWNLOAD), Some(StatusEvent::OpenDownload));
        assert_eq!(map_menu_id(0), None);
        // 退役的旧版设置 ID 8 不再映射到任何动作。
        assert_eq!(map_menu_id(8), None);
    }

    #[test]
    fn menu_items_expose_only_new_settings() {
        for update_available in [false, true] {
            let state = IndicatorMenu {
                point: (0, 0),
                english: false,
                english_enabled: true,
                full_width: true,
                status_bar: true,
                update_available,
            };
            let items = menu_items(&state);
            let labels: Vec<&str> = items.iter().flatten().map(|(_, label, _)| *label).collect();
            assert!(labels.contains(&"设置…"), "labels: {labels:?}");
            assert!(
                !labels.iter().any(|label| label.contains("旧版")),
                "legacy settings must not reappear in the user menu: {labels:?}"
            );
            assert!(
                items.iter().flatten().all(|(id, _, _)| *id != 8),
                "retired legacy settings id must not be reused"
            );
        }
    }
}
