//! Native Windows global hotkeys (Push-to-Talk `Ctrl+Space`, Open Command Bar
//! `Ctrl+Alt+Space`, Voice/Text toggle `Ctrl+D`, Stop `Esc Esc`), `RegisterHotKey`
//! conflict detection, and PTT hold/release key watcher.
//!
//! The OS-neutral hotkey config, parser, and PTT hold state machine live in
//! [`crate::voice`] and are re-exported here.

use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_HOTKEY_ALREADY_REGISTERED, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_HOTKEY, WM_QUIT,
};

use crate::hooks::{self, Pumped};
pub use crate::voice::{
    Hotkey, HotkeyAction, HotkeyBinding, HotkeySet, Modifiers, PttHoldState, PttTransition, parse_hotkey, vk,
};

const PROBE_HOTKEY_ID: i32 = 0x7FF0;
const ID_OPEN_COMMAND_BAR: i32 = 1;
const ID_TOGGLE_VOICE_TEXT: i32 = 2;

fn win32_modifiers(mods: Modifiers) -> HOT_KEY_MODIFIERS {
    HOT_KEY_MODIFIERS(mods.to_win32_bits()) | MOD_NOREPEAT
}

/// Probe whether `hotkey` is already claimed by another application or Windows/IME
/// using `RegisterHotKey` + immediate `UnregisterHotKey`.
/// Returns `Ok(true)` if there IS a conflict, `Ok(false)` if the shortcut is free.
pub fn check_hotkey_conflict(hotkey: &Hotkey) -> Result<bool, String> {
    if hotkey.double_tap {
        // Double-tap shortcuts (like Esc Esc) are observed by WH_KEYBOARD_LL, not RegisterHotKey.
        return Ok(false);
    }
    let mods = win32_modifiers(hotkey.modifiers);
    // SAFETY: registers and immediately unregisters a probe hotkey on the calling thread.
    unsafe {
        match RegisterHotKey(None, PROBE_HOTKEY_ID, mods, hotkey.vk) {
            Ok(()) => {
                let _ = UnregisterHotKey(None, PROBE_HOTKEY_ID);
                Ok(false)
            }
            Err(e) => {
                if e.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() {
                    Ok(true)
                } else {
                    Err(format!("RegisterHotKey probe failed for {}: {e}", hotkey.display()))
                }
            }
        }
    }
}

/// Events emitted by [`HotkeyManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    OpenCommandBar,
    ToggleVoiceText,
}

/// Manages global `RegisterHotKey` bindings on a dedicated Win32 message-loop thread.
pub struct HotkeyManager {
    rx: Receiver<HotkeyEvent>,
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
    /// Any bindings that collided with an existing OS/app hotkey at startup.
    pub conflicts: Vec<HotkeyBinding>,
}

impl HotkeyManager {
    /// Start listening for global `OpenCommandBar` and `ToggleVoiceText` hotkeys.
    /// (Push-to-Talk hold/release is tracked via [`PttKeyWatcher`] so key-up is exact.)
    pub fn start(set: &HotkeySet) -> Result<Self, String> {
        let open = set.open_command_bar.clone();
        let toggle = set.toggle_voice_text.clone();
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, Vec<HotkeyBinding>), String>>();

        let worker = thread::Builder::new()
            .name("freefall-hotkeys".into())
            .spawn(move || {
                let mut conflicts = Vec::new();
                let mut registered_open = false;
                let mut registered_toggle = false;

                // SAFETY: hotkeys are registered, pumped, and unregistered on this thread.
                unsafe {
                    if !open.double_tap {
                        if RegisterHotKey(None, ID_OPEN_COMMAND_BAR, win32_modifiers(open.modifiers), open.vk).is_ok() {
                            registered_open = true;
                        } else {
                            conflicts.push(HotkeyBinding {
                                action: HotkeyAction::OpenCommandBar,
                                hotkey: open.clone(),
                            });
                        }
                    }
                    if !toggle.double_tap {
                        if RegisterHotKey(None, ID_TOGGLE_VOICE_TEXT, win32_modifiers(toggle.modifiers), toggle.vk)
                            .is_ok()
                        {
                            registered_toggle = true;
                        } else {
                            conflicts.push(HotkeyBinding {
                                action: HotkeyAction::ToggleVoiceText,
                                hotkey: toggle.clone(),
                            });
                        }
                    }

                    let _ = ready_tx.send(Ok((GetCurrentThreadId(), conflicts)));

                    let mut msg = MSG::default();
                    while let Pumped::Message = hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                        if msg.message == WM_HOTKEY {
                            match msg.wParam.0 as i32 {
                                ID_OPEN_COMMAND_BAR => {
                                    let _ = tx.send(HotkeyEvent::OpenCommandBar);
                                }
                                ID_TOGGLE_VOICE_TEXT => {
                                    let _ = tx.send(HotkeyEvent::ToggleVoiceText);
                                }
                                _ => {}
                            }
                        } else {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }

                    if registered_open {
                        let _ = UnregisterHotKey(None, ID_OPEN_COMMAND_BAR);
                    }
                    if registered_toggle {
                        let _ = UnregisterHotKey(None, ID_TOGGLE_VOICE_TEXT);
                    }
                }
            })
            .map_err(|e| format!("hotkeys thread: {e}"))?;

        let (thread_id, conflicts) = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "hotkeys thread did not start")??;

        Ok(Self {
            rx,
            thread_id,
            worker: Some(worker),
            conflicts,
        })
    }

    pub fn drain(&self) -> Vec<HotkeyEvent> {
        self.rx.try_iter().collect()
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        // SAFETY: signals the hotkey message-loop thread to exit and unregister hotkeys.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Polls physical Win32 key state (`GetAsyncKeyState`) via [`PttHoldState`] to
/// detect Push-to-Talk hold & release edges cleanly (e.g. `Ctrl+Space`).
pub struct PttKeyWatcher {
    state: PttHoldState,
}

impl PttKeyWatcher {
    pub fn new(hotkey: Hotkey) -> Self {
        Self {
            state: PttHoldState::new(hotkey),
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.is_active()
    }

    pub fn poll(&mut self) -> PttTransition {
        let mods = read_modifiers();
        let trigger_down = key_down(self.state.hotkey().vk as i32);
        self.state.update(mods, trigger_down)
    }
}

fn key_down(vkey: i32) -> bool {
    // SAFETY: GetAsyncKeyState is thread-safe and reads the high bit (0x8000) for down state.
    unsafe { (GetAsyncKeyState(vkey) as u16 & 0x8000) != 0 }
}

fn read_modifiers() -> Modifiers {
    Modifiers {
        ctrl: key_down(vk::CONTROL as i32) || key_down(vk::LCONTROL as i32) || key_down(vk::RCONTROL as i32),
        alt: key_down(vk::MENU as i32) || key_down(vk::LMENU as i32) || key_down(vk::RMENU as i32),
        shift: key_down(vk::SHIFT as i32) || key_down(vk::LSHIFT as i32) || key_down(vk::RSHIFT as i32),
        win: key_down(vk::LWIN as i32) || key_down(vk::RWIN as i32),
    }
}
