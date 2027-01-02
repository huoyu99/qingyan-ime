//! 轻言独立语音原型（spike）：不装 TSF、不连原 Server IPC。
//!
//! 自有受控测试窗是当前唯一可证明的普通目标：前台窗口与键盘焦点必须
//! 同时是本进程的测试窗编辑框，否则一律按 Unknown 拒绝录音。外部应用
//! （Notepad/Edge/Electron）要等可证明的字段证据接入后再放行，绝不因
//! 没有 TSF 就放宽 Private/Unknown/InPrivate/Guest。
//!
//! 触发：按住 F9 说话、松开收尾；或在测试窗编辑框内长按右键（复用
//! Server 的鼠标钩子状态机，短按菜单原样）。识别复用 `VoiceSession`
//! 默认 WASAPI 录音 + SenseVoice 离线装配，模型只读不下载。

/// 一次触发绑定的目标证据（窗口/编辑框句柄数值 + 进程号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    window: u64,
    edit: u64,
    pid: u32,
}

/// 触发源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Keyboard,
    Mouse,
}

/// 代次/目标门控：纯逻辑，可单测。
///
/// 每段录音绑定 (generation, target)；焦点切走即取消并作废代次，
/// 晚到的 Final 因代次或目标不符被丢弃，绝不提交到新字段。
#[derive(Debug, Default)]
struct Gate {
    generation: u64,
    active: Option<(u64, Target, Source)>,
    /// 收尾中又按下且仍按住：当前段交付后立即开新段（快速重触发）。
    pending: Option<Source>,
}

impl Gate {
    /// 开始一段；已有活动段时排队等待（返回 None），不抢占。
    fn begin(&mut self, target: Target, source: Source) -> Option<u64> {
        if self.active.is_some() {
            self.pending = Some(source);
            return None;
        }
        self.generation += 1;
        self.active = Some((self.generation, target, source));
        Some(self.generation)
    }

    /// 活动段的代次与目标。
    fn active(&self) -> Option<(u64, Target, Source)> {
        self.active
    }

    /// 取消活动段并作废代次（失焦/关窗/ Esc）：晚结果不再有效。
    fn cancel(&mut self) {
        if self.active.take().is_some() {
            self.generation += 1;
        }
        self.pending = None;
    }

    /// 排队触发松开了：不再补开。
    fn drop_pending(&mut self, source: Source) {
        if self.pending == Some(source) {
            self.pending = None;
        }
    }

    /// 一段交付（Final/Failed）后结算：校验代次与当前目标仍一致才允许
    /// 提交；返回排队等待的触发源（仍按住时由调用方立即补开）。
    fn settle(&mut self, generation: u64, now: Option<Target>) -> (bool, Option<Source>) {
        let Some((generation_id, target, _)) = self.active else {
            return (false, None);
        };
        if generation_id != generation {
            // 旧段晚结果：作废它，但不结算正在进行的当前段。
            return (false, None);
        }
        self.active = None;
        (now == Some(target), self.pending.take())
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("qingjian-voice-standalone 只支持 Windows（WASAPI + Win32 测试窗）");
}

#[cfg(windows)]
fn main() {
    windows_main::run();
}

#[cfg(windows)]
mod windows_main {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;

    use qingjian_platform::protocol::SessionId;
    use qingjian_platform::{VoiceConfig, dirs};
    use qingjian_windows_server::voice::{
        MouseHook, MouseVoice, VoiceOutcome, VoiceSession, build_transcriber, unavailable_reason,
    };
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_ESCAPE, VK_F9};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOVSCROLL,
        ES_MULTILINE, ES_WANTRETURN, GetForegroundWindow, GetMessageW, HHOOK, HMENU, IDC_ARROW,
        LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW, SW_SHOW,
        SendMessageW, SetForegroundWindow, SetWindowTextW, SetWindowsHookExW, ShowWindow,
        TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE,
        WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
        WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
        WS_VSCROLL,
    };
    use windows::core::{PCWSTR, w};

    use super::{Gate, Source, Target};

    const SESSION: SessionId = SessionId(1);
    /// EM_REPLACESEL：把文本替换进编辑框选区（无选区即插入光标处）。
    const EM_REPLACESEL: u32 = 0x00C2;
    /// 低级键盘钩子注入标志（LLKHF_INJECTED）：合成键不触发，避免夹具误判物理键。
    const LLKHF_INJECTED: u32 = 0x10;

    static KEY_DOWN: AtomicBool = AtomicBool::new(false);
    static mut KEY_EVENTS: Option<Sender<i8>> = None;

    unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected = info.flags.0 & LLKHF_INJECTED != 0;
            if !injected && info.vkCode == VK_F9.0 as u32 {
                let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let up = matches!(wparam.0 as u32, WM_KEYUP | WM_SYSKEYUP);
                if down && !KEY_DOWN.swap(true, Ordering::SeqCst) {
                    send_key(1);
                } else if up && KEY_DOWN.swap(false, Ordering::SeqCst) {
                    send_key(0);
                }
                // F9 只归原型：吞掉免得宿主应用收到功能键。
                return LRESULT(1);
            }
            if !injected && info.vkCode == VK_ESCAPE.0 as u32 && wparam.0 as u32 == WM_KEYDOWN {
                send_key(-1);
                // Esc 不吞：只作取消信号，宿主照常收到。
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn send_key(event: i8) {
        // SAFETY: KEY_EVENTS 只在装钩子前写一次、摘钩子后清，单线程消息循环。
        unsafe {
            if let Some(sender) = &*(&raw const KEY_EVENTS) {
                let _ = sender.send(event);
            }
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct App {
        window: HWND,
        edit: HWND,
        status: HWND,
        voice: VoiceSession,
        mouse: MouseHook,
        gate: Gate,
        key_held: bool,
        mouse_held: bool,
        config: VoiceConfig,
        last_status: String,
    }

    impl App {
        /// 当前可证明的普通目标：前台是测试窗且焦点在编辑框。
        fn target_now(&self) -> Option<Target> {
            let foreground = unsafe { GetForegroundWindow() };
            let focus = unsafe { GetFocus() };
            (foreground == self.window && focus == self.edit).then(|| Target {
                window: self.window.0 as u64,
                edit: self.edit.0 as u64,
                pid: unsafe { GetCurrentProcessId() },
            })
        }

        fn set_status(&mut self, text: &str) {
            if self.last_status != text {
                self.last_status = text.to_owned();
                let wide = wide(text);
                let _ = unsafe { SetWindowTextW(self.status, PCWSTR(wide.as_ptr())) };
            }
        }

        fn begin(&mut self, source: Source) {
            let Some(target) = self.target_now() else {
                eprintln!("[standalone] trigger rejected: target unknown/private");
                self.set_status("已拒绝：焦点不在受控测试框（Unknown 不录音）");
                return;
            };
            match self.gate.begin(target, source) {
                Some(generation) => {
                    self.voice.recover_if_idle();
                    if self.voice.key_down(SESSION) {
                        eprintln!(
                            "[standalone] recording start generation_id={generation} source={source:?}"
                        );
                        self.set_status("🎙 请开始说话");
                    } else {
                        let reason = unavailable_reason(
                            &self.config,
                            dirs::user_dirs().as_ref(),
                            self.voice.available(),
                        )
                        .unwrap_or_else(|| "语音不可用".to_owned());
                        eprintln!(
                            "[standalone] recording failed to start generation_id={generation}"
                        );
                        self.set_status(&reason);
                        self.gate.cancel();
                    }
                }
                None => {
                    eprintln!("[standalone] trigger queued while finishing source={source:?}");
                }
            }
        }

        fn end(&mut self, source: Source) {
            self.gate.drop_pending(source);
            if matches!(self.gate.active(), Some((_, _, active)) if active == source) {
                self.voice.key_up(SESSION);
            }
        }

        fn cancel_active(&mut self, why: &str) {
            if let Some((generation, _, _)) = self.gate.active() {
                eprintln!("[standalone] recording cancelled generation_id={generation} why={why}");
                self.voice.cancel();
                self.gate.cancel();
                self.set_status("已取消（焦点切换/关闭）");
            }
        }

        fn tick(&mut self) {
            // 失焦即取消：录音与收尾都查，晚结果不进新字段。
            if self.gate.active().is_some() && self.target_now().is_none() {
                self.cancel_active("focus-lost");
            }
            // 鼠标门控只在目标可证明时开；其余时刻右键完全原样。
            let gate = (self.target_now().is_some() && !self.key_held).then_some(SESSION);
            self.mouse.sync_gate(gate);
            for event in self.mouse.drain() {
                match event {
                    MouseVoice::Down { .. } => {
                        self.mouse_held = true;
                        self.begin(Source::Mouse);
                    }
                    MouseVoice::Up { .. } => {
                        self.mouse_held = false;
                        self.end(Source::Mouse);
                    }
                }
            }
            if let Some(prompt) = self.voice.prompt_text() {
                self.set_status(&prompt);
            }
            if let Some(outcome) = self.voice.advance() {
                let generation = self
                    .gate
                    .active()
                    .map(|(generation_id, _, _)| generation_id)
                    .unwrap_or(0);
                let (valid, pending) = self.gate.settle(generation, self.target_now());
                match outcome {
                    VoiceOutcome::Final { text, .. } if valid && !text.is_empty() => {
                        let wide = wide(&text);
                        unsafe {
                            SendMessageW(
                                self.edit,
                                EM_REPLACESEL,
                                Some(WPARAM(1)),
                                Some(LPARAM(wide.as_ptr() as isize)),
                            );
                        }
                        eprintln!(
                            "[standalone] commit generation_id={generation} chars={}",
                            text.chars().count()
                        );
                        self.set_status("已上屏。按住 F9 或长按右键继续");
                    }
                    VoiceOutcome::Final { .. } => {
                        eprintln!("[standalone] late final dropped generation_id={generation}");
                        self.set_status("结果已作废（目标已变）");
                    }
                    VoiceOutcome::Failed { .. } => {
                        let reason = self.voice.status().unwrap_or("没听清，再试一次").to_owned();
                        eprintln!("[standalone] segment failed generation_id={generation}");
                        self.set_status(&reason);
                    }
                }
                // 快速重触发：排队那记还按着就立即开新段。
                if let Some(source) = pending {
                    let held = match source {
                        Source::Keyboard => self.key_held,
                        Source::Mouse => self.mouse_held,
                    };
                    if held {
                        self.begin(source);
                    }
                }
            }
        }
    }

    fn parse_model_dir() -> Option<String> {
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--model-dir" {
                return args.next();
            }
            if arg == "--help" || arg == "-h" {
                println!(
                    "qingjian-voice-standalone [--model-dir <SenseVoice 目录>]\n\
                     按住 F9 或在测试框长按右键说话，松开上屏；Esc 取消。\n\
                     不装 TSF、不连原 Server；焦点不在测试框一律不录音。"
                );
                std::process::exit(0);
            }
        }
        None
    }

    pub fn run() {
        let mut config = VoiceConfig::default();
        if let Some(dir) = parse_model_dir() {
            config.model_dir = dir;
        }
        let module = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        let instance = HINSTANCE::from(module);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
            lpszClassName: w!("QingyanStandaloneVoice"),
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            eprintln!("[standalone] window class registration failed");
            return;
        }
        let window = match unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("QingyanStandaloneVoice"),
                w!("轻言独立语音（受控测试）"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                0x8000_0000u32 as i32,
                0x8000_0000u32 as i32,
                640,
                420,
                None,
                None,
                Some(instance),
                None,
            )
        } {
            Ok(hwnd) => hwnd,
            Err(error) => {
                eprintln!("[standalone] create window failed: {error}");
                return;
            }
        };
        let edit = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("EDIT"),
                w!(""),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_BORDER
                    | WS_VSCROLL
                    | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32),
                16,
                16,
                592,
                300,
                Some(window),
                Some(HMENU(100 as *mut c_void)),
                Some(instance),
                None,
            )
        };
        let status = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("按住 F9 或长按右键说话，松开上屏；Esc 取消"),
                WS_CHILD | WS_VISIBLE,
                16,
                328,
                592,
                24,
                Some(window),
                Some(HMENU(101 as *mut c_void)),
                Some(instance),
                None,
            )
        };
        let (Ok(edit), Ok(status)) = (edit, status) else {
            eprintln!("[standalone] create controls failed");
            let _ = unsafe { DestroyWindow(window) };
            return;
        };

        let (key_sender, key_events): (Sender<i8>, Receiver<i8>) = mpsc::channel();
        unsafe { *(&raw mut KEY_EVENTS) = Some(key_sender) };
        let keyboard_hook: Option<HHOOK> =
            unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(instance), 0) }
                .ok();
        if keyboard_hook.is_none() {
            eprintln!("[standalone] keyboard hook install failed; mouse trigger only");
        }

        let mut voice = VoiceSession::default();
        voice.set_transcriber(build_transcriber(&config, dirs::user_dirs().as_ref()));
        let mut mouse = MouseHook::new();
        mouse.set_enabled(true);
        let mut app = App {
            window,
            edit,
            status,
            voice,
            mouse,
            gate: Gate::default(),
            key_held: false,
            mouse_held: false,
            config,
            last_status: String::new(),
        };
        if !app.voice.available() {
            let reason = unavailable_reason(&app.config, dirs::user_dirs().as_ref(), false)
                .unwrap_or_else(|| "语音不可用".to_owned());
            app.set_status(&reason);
        }
        let _ = unsafe { ShowWindow(window, SW_SHOW) };
        let _ = unsafe { SetForegroundWindow(window) };
        let _ = unsafe { SetFocus(Some(edit)) };
        eprintln!("[standalone] ready: hold F9 or right-button in the test box");

        let mut msg = MSG::default();
        loop {
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_QUIT {
                    app.cancel_active("window-closed");
                    if let Some(hook) = keyboard_hook {
                        let _ = unsafe { UnhookWindowsHookEx(hook) };
                    }
                    unsafe { *(&raw mut KEY_EVENTS) = None };
                    return;
                }
                let _ = unsafe { TranslateMessage(&msg) };
                unsafe { windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg) };
            }
            while let Ok(event) = key_events.try_recv() {
                match event {
                    1 => {
                        app.key_held = true;
                        app.begin(Source::Keyboard);
                    }
                    0 => {
                        app.key_held = false;
                        app.end(Source::Keyboard);
                    }
                    _ => app.cancel_active("escape"),
                }
            }
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(edit: u64) -> Target {
        Target {
            window: 10,
            edit,
            pid: 42,
        }
    }

    #[test]
    fn begin_binds_generation_and_target() {
        let mut gate = Gate::default();
        let generation_id = gate.begin(target(1), Source::Keyboard).unwrap();
        assert_eq!(
            gate.active(),
            Some((generation_id, target(1), Source::Keyboard))
        );
        let (valid, pending) = gate.settle(generation_id, Some(target(1)));
        assert!(valid);
        assert_eq!(pending, None);
    }

    #[test]
    fn late_final_after_focus_switch_is_dropped() {
        let mut gate = Gate::default();
        let generation_id = gate.begin(target(1), Source::Mouse).unwrap();
        // 焦点切到另一字段：目标不符，晚结果作废。
        let (valid, _) = gate.settle(generation_id, Some(target(2)));
        assert!(!valid);
        // 焦点丢失（None）同样作废。
        let generation_id = gate.begin(target(1), Source::Keyboard).unwrap();
        let (valid, _) = gate.settle(generation_id, None);
        assert!(!valid);
    }

    #[test]
    fn cancel_invalidates_generation() {
        let mut gate = Gate::default();
        let generation_id = gate.begin(target(1), Source::Keyboard).unwrap();
        gate.cancel();
        let (valid, _) = gate.settle(generation_id, Some(target(1)));
        assert!(!valid);
        // 取消后新段代次严格递增，旧代次永不复活。
        let next = gate.begin(target(1), Source::Keyboard).unwrap();
        assert!(next > generation_id + 1);
    }

    #[test]
    fn rapid_retrigger_queues_then_settles_to_pending() {
        let mut gate = Gate::default();
        let generation_id = gate.begin(target(1), Source::Keyboard).unwrap();
        // 收尾中再按下：排队不抢占。
        assert_eq!(gate.begin(target(1), Source::Keyboard), None);
        let (valid, pending) = gate.settle(generation_id, Some(target(1)));
        assert!(valid);
        assert_eq!(pending, Some(Source::Keyboard));
        // 排队那记松开后不再补开。
        let generation_id = gate.begin(target(1), Source::Mouse).unwrap();
        assert_eq!(gate.begin(target(1), Source::Keyboard), None);
        gate.drop_pending(Source::Keyboard);
        let (_, pending) = gate.settle(generation_id, Some(target(1)));
        assert_eq!(pending, None);
    }

    #[test]
    fn aba_switch_never_commits_to_wrong_field() {
        let mut gate = Gate::default();
        let generation_a = gate.begin(target(1), Source::Keyboard).unwrap();
        gate.cancel(); // 切到 B
        let generation_b = gate.begin(target(2), Source::Keyboard).unwrap();
        // A 的晚结果在 B 段期间到达：代次不符作废，且不结算 B 段。
        let (valid, _) = gate.settle(generation_a, Some(target(2)));
        assert!(!valid);
        assert_eq!(
            gate.active().map(|(generation_id, _, _)| generation_id),
            Some(generation_b)
        );
    }
}
