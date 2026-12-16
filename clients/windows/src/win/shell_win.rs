//! Native Windows 11 Mica/Acrylic windows: Skydive Command Bar, System Tray Popover,
//! Onboarding, Settings (with HKCU Run auto-start & Credential Manager helpers), and History.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Once;

use windows::Win32::Foundation::{HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dwm::{
    DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE, DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowRect,
    HTCAPTION, HWND_TOPMOST, RegisterClassExW, SPI_GETWORKAREA, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW, SetForegroundWindow, SetWindowPos,
    ShowWindow, SystemParametersInfoW, WM_CHAR, WM_CLOSE, WM_EXITSIZEMOVE, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_NCLBUTTONDOWN, WNDCLASSEXW, WS_CAPTION, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPED, WS_POPUP,
    WS_SYSMENU, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::cred::{CredStore, WinCredStore};
use crate::ui::layout::{
    CommandBarLayout, OnboardingLayout, PopoverContentFlags, PopoverLayout, Rect, SettingsLayout, layout_command_bar,
    layout_onboarding, layout_popover, layout_settings,
};
use crate::ui::theme::{BASE_DPI, Color, Palette, ThemeConfig, ThemeMode, Typography};
use crate::win::d2d::{
    CommandBarVisualState, D2dContext, OnboardingVisualState, PopoverVisualState, SettingsVisualState,
    draw_command_bar, draw_onboarding, draw_popover, draw_settings, draw_text, read_wic_bitmap_bgra, to_d2d_color,
    to_d2d_rounded,
};
use crate::win::overlay_win::present_layered_bgra;

static SHELL_CLASS_ONCE: Once = Once::new();
const SHELL_CLASS_NAME: PCWSTR = w!("FreefallShellWindow");
const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE_NAME: PCWSTR = w!("Freefall");
const PERSONALIZE_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
const CF_UNICODETEXT_FMT: u32 = 13;

/// Raw Win32 UI event captured by `shell_wndproc` for CommandBar, Popover, and Dialog windows.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellWindowEvent {
    LeftDown { x: f32, y: f32 },
    Char(char),
    KeyDown { vk: u16 },
    CloseRequested,
    Moved { x: f32, y: f32 },
}

thread_local! {
    static SHELL_EVENTS: RefCell<HashMap<isize, Vec<ShellWindowEvent>>> = RefCell::new(HashMap::new());
}

fn push_shell_event(hwnd: HWND, event: ShellWindowEvent) {
    SHELL_EVENTS.with(|map| {
        map.borrow_mut().entry(hwnd.0 as isize).or_default().push(event);
    });
}

fn take_shell_events(hwnd: HWND) -> Vec<ShellWindowEvent> {
    SHELL_EVENTS.with(|map| {
        map.borrow_mut()
            .get_mut(&(hwnd.0 as isize))
            .map(std::mem::take)
            .unwrap_or_default()
    })
}

fn remove_shell_events(hwnd: HWND) {
    SHELL_EVENTS.with(|map| {
        map.borrow_mut().remove(&(hwnd.0 as isize));
    });
}

/// Reads UTF-16 text from the Windows clipboard (`CF_UNICODETEXT`), if available.
pub fn clipboard_get_text() -> Option<String> {
    // SAFETY: standard Win32 OpenClipboard / GetClipboardData / GlobalLock / CloseClipboard sequence.
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            let handle: HANDLE = GetClipboardData(CF_UNICODETEXT_FMT).ok()?;
            if handle.0.is_null() {
                return None;
            }
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 65_536 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(hglobal);
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Writes UTF-16 text into the Windows clipboard (`CF_UNICODETEXT`).
pub fn clipboard_set_text(text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    // SAFETY: allocates movable global memory, copies NUL-terminated UTF-16 string, transfers ownership to clipboard.
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let ok = (|| -> bool {
            if EmptyClipboard().is_err() {
                return false;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
                return false;
            };
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(hmem);
            SetClipboardData(CF_UNICODETEXT_FMT, Some(HANDLE(hmem.0))).is_ok()
        })();
        let _ = CloseClipboard();
        ok
    }
}

/// Windows 11 DWM system backdrop selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropKind {
    Mica,
    Acrylic,
    None,
}

/// Applies Windows 11 immersive dark mode, rounded corners (`DWMWCP_ROUND`), and
/// Mica/Acrylic system backdrop (`DWMWA_SYSTEMBACKDROP_TYPE`).
/// Unsupported attributes on Windows 10 are ignored gracefully.
pub fn apply_win11_style(hwnd: HWND, backdrop: BackdropKind, dark_mode: bool) {
    let dark = BOOL::from(dark_mode);
    let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
    let sb: DWM_SYSTEMBACKDROP_TYPE = match backdrop {
        BackdropKind::Mica => DWMSBT_MAINWINDOW,
        BackdropKind::Acrylic => DWMSBT_TRANSIENTWINDOW,
        BackdropKind::None => DWMSBT_NONE,
    };
    // SAFETY: valid HWND and properly sized stack values passed to DwmSetWindowAttribute.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&raw const sb).cast(),
            std::mem::size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        );
    }
}

/// Detects whether Windows Apps are configured to use Dark Mode via the user registry.
pub fn detect_system_theme_mode() -> ThemeMode {
    // SAFETY: read-only registry query on HKCU Personalize key.
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PERSONALIZE_SUBKEY,
            Some(0),
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return ThemeMode::Dark;
        }
        let mut val = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut kind = REG_DWORD;
        let res = RegQueryValueExW(
            hkey,
            w!("AppsUseLightTheme"),
            None,
            Some(&mut kind),
            Some((&raw mut val).cast()),
            Some(&mut size),
        );
        let _ = RegCloseKey(hkey);
        if res.is_ok() && val != 0 {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        }
    }
}

/// Queries the primary monitor work area (excluding taskbar) in DIPs/pixels.
pub fn primary_work_area() -> Rect {
    let mut rc = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes into a valid RECT pointer.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut rc).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if ok && rc.right > rc.left && rc.bottom > rc.top {
        Rect::new(
            rc.left as f32,
            rc.top as f32,
            (rc.right - rc.left) as f32,
            (rc.bottom - rc.top) as f32,
        )
    } else {
        Rect::new(0.0, 0.0, 1920.0, 1040.0)
    }
}

/// Enables or disables "Open Freefall at Windows sign-in" via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_open_at_login(enable: bool, exe_path: &Path) -> Result<(), String> {
    // SAFETY: opens HKCU Run key and sets or deletes the `Freefall` value.
    unsafe {
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            Some(0),
            None,
            windows::Win32::System::Registry::REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .map_err(|e| format!("RegCreateKeyExW(Run): {e}"))?;

        let result = if enable {
            let quoted = format!("\"{}\"", exe_path.display());
            let wide: Vec<u16> = quoted.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
            RegSetValueExW(hkey, RUN_VALUE_NAME, Some(0), REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("RegSetValueExW(Run): {e}"))
        } else {
            let _ = RegDeleteValueW(hkey, RUN_VALUE_NAME);
            Ok(())
        };
        let _ = RegCloseKey(hkey);
        result
    }
}

/// Checks whether Freefall is registered in `HKCU\...\Run`.
pub fn is_open_at_login() -> bool {
    // SAFETY: read-only query on HKCU Run key.
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_QUERY_VALUE, &mut hkey).is_err() {
            return false;
        }
        let mut size = 0u32;
        let present = RegQueryValueExW(hkey, RUN_VALUE_NAME, None, None, None, Some(&mut size)).is_ok() && size > 0;
        let _ = RegCloseKey(hkey);
        present
    }
}

/// Saves a provider API key into Windows Credential Manager (`Freefall:<KEY_NAME>`).
pub fn save_provider_api_key(key_name: &str, secret: &str) -> Result<(), String> {
    WinCredStore.set(key_name, secret)
}

/// Checks whether a provider API key is present in Windows Credential Manager.
pub fn has_provider_api_key(key_name: &str) -> bool {
    WinCredStore.has(key_name).unwrap_or(false)
}

// ------------------------------------------------------------------ CommandBarWindow

/// Skydive-style top-center `420 x 46` DIP floating command capsule.
pub struct CommandBarWindow {
    hwnd: HWND,
    layout: CommandBarLayout,
    visible: bool,
    dpi: f32,
}

impl CommandBarWindow {
    pub fn create(saved_pos: Option<(f32, f32)>, theme: ThemeConfig) -> Result<Self, String> {
        register_shell_class();
        let work = primary_work_area();
        let layout = layout_command_bar(work, saved_pos, false);
        // Focusable on click so users can type directly into the command bar input field.
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;

        // SAFETY: standard Win32 popup window creation with registered class.
        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            CreateWindowExW(
                ex_style,
                SHELL_CLASS_NAME,
                w!("Freefall Command Bar"),
                WS_POPUP,
                layout.window.x as i32,
                layout.window.y as i32,
                layout.window.w as i32,
                layout.window.h as i32,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("CommandBarWindow CreateWindowExW: {e}"))?
        };
        apply_win11_style(hwnd, BackdropKind::Acrylic, theme.mode == ThemeMode::Dark);
        Ok(Self {
            hwnd,
            layout,
            visible: false,
            dpi: BASE_DPI,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn layout(&self) -> CommandBarLayout {
        self.layout
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn drain_events(&self) -> Vec<ShellWindowEvent> {
        take_shell_events(self.hwnd)
    }

    pub fn focus(&self) {
        // SAFETY: activates and gives keyboard focus to the command bar.
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    /// Initiates a native Win32 caption drag when the user clicks empty space on the capsule.
    pub fn begin_drag(&self) {
        // SAFETY: standard ReleaseCapture + WM_NCLBUTTONDOWN(HTCAPTION) drag handoff.
        unsafe {
            let _ = ReleaseCapture();
            let _ = SendMessageW(
                self.hwnd,
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(LPARAM(0)),
            );
        }
    }

    pub fn show(&mut self) {
        // SAFETY: shows command bar without stealing focus from active app on initial launch.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        self.visible = true;
    }

    pub fn hide(&mut self) {
        // SAFETY: hides the window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
    }

    pub fn toggle(&mut self) {
        if self.visible {
            self.hide();
        } else {
            self.show();
            self.focus();
        }
    }

    pub fn render(
        &mut self,
        ctx: &D2dContext,
        state: &CommandBarVisualState,
        saved_pos: Option<(f32, f32)>,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        self.layout = layout_command_bar(primary_work_area(), saved_pos, state.active);
        let w = self.layout.window.w.max(1.0) as u32;
        let h = self.layout.window.h.max(1.0) as u32;
        let (bitmap, rt) = ctx.create_wic_target(w, h, self.dpi)?;
        let palette = Palette::for_config(theme);

        // SAFETY: paired BeginDraw/EndDraw.
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }
        let res = draw_command_bar(&rt, &ctx.dwrite, &self.layout, state, &palette);
        // SAFETY: completes D2D draw batch.
        let end_res = unsafe { rt.EndDraw(None, None) };
        res?;
        end_res.map_err(|e| format!("CommandBar EndDraw: {e}"))?;

        let (bw, bh, pixels) = read_wic_bitmap_bgra(&bitmap)?;
        present_layered_bgra(
            self.hwnd,
            self.layout.window.x as i32,
            self.layout.window.y as i32,
            bw,
            bh,
            &pixels,
        )
    }
}

impl Drop for CommandBarWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            remove_shell_events(self.hwnd);
            // SAFETY: destroys owned HWND.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

// ------------------------------------------------------------------ PopoverWindow

/// Interactive sub-button rectangles inside the Popover's Answer card (matching `d2d::draw_popover`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopoverAnswerHitAreas {
    pub dismiss_btn: Rect,
    pub copy_btn: Rect,
}

impl PopoverAnswerHitAreas {
    pub fn from_card(card: Rect) -> Self {
        let dismiss_btn = Rect::new(card.right() - 24.0, card.y + 5.0, 18.0, 18.0);
        let btn_h = 20.0;
        let btn_y = card.bottom() - 28.0;
        let copy_btn = Rect::new(card.x + 10.0, btn_y, 50.0, btn_h);
        Self { dismiss_btn, copy_btn }
    }
}

/// System Tray anchored `360` DIP Popover window.
pub struct PopoverWindow {
    hwnd: HWND,
    layout: PopoverLayout,
    visible: bool,
    dpi: f32,
}

impl PopoverWindow {
    pub fn create(tray_rect: Rect, theme: ThemeConfig) -> Result<Self, String> {
        register_shell_class();
        let layout = layout_popover(primary_work_area(), tray_rect, PopoverContentFlags::default());
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED;

        // SAFETY: standard Win32 popup window creation.
        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            CreateWindowExW(
                ex_style,
                SHELL_CLASS_NAME,
                w!("Freefall"),
                WS_POPUP,
                layout.window.x as i32,
                layout.window.y as i32,
                layout.window.w as i32,
                layout.window.h as i32,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("PopoverWindow CreateWindowExW: {e}"))?
        };
        apply_win11_style(hwnd, BackdropKind::Acrylic, theme.mode == ThemeMode::Dark);
        Ok(Self {
            hwnd,
            layout,
            visible: false,
            dpi: BASE_DPI,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn layout(&self) -> &PopoverLayout {
        &self.layout
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn drain_events(&self) -> Vec<ShellWindowEvent> {
        take_shell_events(self.hwnd)
    }

    pub fn focus(&self) {
        // SAFETY: brings popover to foreground and sets keyboard focus.
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    pub fn show(&mut self) {
        // SAFETY: shows and focuses popover window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
        self.visible = true;
    }

    pub fn hide(&mut self) {
        // SAFETY: hides popover window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
    }

    pub fn toggle(&mut self) {
        if self.visible {
            self.hide();
        } else {
            self.show();
        }
    }

    pub fn render(
        &mut self,
        ctx: &D2dContext,
        tray_rect: Rect,
        state: &PopoverVisualState,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        let flags = PopoverContentFlags {
            has_banner: state.privacy_banner.is_some(),
            has_answer: state.answer_text.is_some(),
            has_active_task: state.active_task.is_some(),
            recent_count: state.recent_tasks.len(),
        };
        self.layout = layout_popover(primary_work_area(), tray_rect, flags);
        let w = self.layout.window.w.max(1.0) as u32;
        let h = self.layout.window.h.max(1.0) as u32;
        let (bitmap, rt) = ctx.create_wic_target(w, h, self.dpi)?;
        let palette = Palette::for_config(theme);

        // SAFETY: paired BeginDraw/EndDraw.
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }
        let res = draw_popover(&rt, &ctx.factory, &ctx.dwrite, &self.layout, state, &palette);
        // SAFETY: completes D2D draw batch.
        let end_res = unsafe { rt.EndDraw(None, None) };
        res?;
        end_res.map_err(|e| format!("Popover EndDraw: {e}"))?;

        let (bw, bh, pixels) = read_wic_bitmap_bgra(&bitmap)?;
        present_layered_bgra(
            self.hwnd,
            self.layout.window.x as i32,
            self.layout.window.y as i32,
            bw,
            bh,
            &pixels,
        )
    }
}

impl Drop for PopoverWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            remove_shell_events(self.hwnd);
            // SAFETY: destroys owned HWND.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

// ------------------------------------------------------------------ ShellDialogWindow (Onboarding / Settings)

/// Hit-testable interactive rectangles in the Settings dialog (`700x520` DIP).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingsHitAreas {
    pub nav_items: [Rect; 7],
    pub drive_toggle: Rect,
    pub speed_segments: [Rect; 3],
    pub autostart_toggle: Rect,
    pub key_input: Rect,
    pub save_key_btn: Rect,
    pub close_btn: Rect,
}

impl SettingsHitAreas {
    pub fn compute() -> Self {
        let layout = layout_settings();
        let p = layout.pane.inset(22.0, 18.0);
        let close_btn = Rect::new(p.right() - 64.0, p.y, 64.0, 26.0);
        let card1 = Rect::new(p.x, p.y + 34.0, p.w, 170.0);
        let drive_toggle = Rect::new(card1.right() - 54.0, card1.y + 34.0, 40.0, 22.0);
        let seg_track_w = 228.0;
        let seg_track_h = 26.0;
        let seg_track = Rect::new(
            card1.right() - 14.0 - seg_track_w,
            card1.y + 66.0,
            seg_track_w,
            seg_track_h,
        );
        let seg_w = seg_track.w / 3.0;
        let speed_segments = [
            Rect::new(seg_track.x, seg_track.y, seg_w, seg_track.h),
            Rect::new(seg_track.x + seg_w, seg_track.y, seg_w, seg_track.h),
            Rect::new(seg_track.x + seg_w * 2.0, seg_track.y, seg_w, seg_track.h),
        ];
        let autostart_toggle = Rect::new(card1.right() - 54.0, card1.y + 132.0, 40.0, 22.0);
        let card2 = Rect::new(p.x, card1.bottom() + 14.0, p.w, 156.0);
        let card3 = Rect::new(p.x, card2.bottom() + 14.0, p.w, 68.0);
        let key_input = Rect::new(card3.x + 14.0, card3.y + 34.0, card3.w - 118.0, 26.0);
        let save_key_btn = Rect::new(card3.right() - 96.0, card3.y + 34.0, 82.0, 26.0);
        Self {
            nav_items: layout.nav_items,
            drive_toggle,
            speed_segments,
            autostart_toggle,
            key_input,
            save_key_btn,
            close_btn,
        }
    }
}

/// Hit-testable interactive rectangles in the Onboarding dialog (`720x700` DIP).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnboardingHitAreas {
    pub step_pills: [Rect; 3],
    pub key_input: Rect,
    pub save_key_btn: Rect,
    pub back_btn: Rect,
    pub skip_btn: Rect,
    pub primary_btn: Rect,
}

impl OnboardingHitAreas {
    pub fn compute() -> Self {
        let layout = layout_onboarding(110.0);
        let c = layout.content;
        let card1 = Rect::new(c.x, c.y, c.w, 126.0);
        let key_input = Rect::new(card1.x + 16.0, card1.y + 94.0, card1.w - 130.0, 24.0);
        let save_key_btn = Rect::new(card1.right() - 106.0, card1.y + 94.0, 90.0, 24.0);
        Self {
            step_pills: layout.step_pills,
            key_input,
            save_key_btn,
            back_btn: layout.back_btn,
            skip_btn: layout.skip_btn,
            primary_btn: layout.primary_btn,
        }
    }
}

fn fill_rounded_local(rt: &ID2D1RenderTarget, rect: Rect, radius: f32, color: Color) -> Result<(), String> {
    // SAFETY: valid render target and color brush.
    unsafe {
        let brush = rt
            .CreateSolidColorBrush(&to_d2d_color(color), None)
            .map_err(|e| format!("CreateSolidColorBrush: {e}"))?;
        let rr = to_d2d_rounded(rect, radius);
        rt.FillRoundedRectangle(&rr, &brush);
    }
    Ok(())
}

fn stroke_rounded_local(
    rt: &ID2D1RenderTarget,
    rect: Rect,
    radius: f32,
    color: Color,
    width: f32,
) -> Result<(), String> {
    // SAFETY: valid render target and color brush.
    unsafe {
        let brush = rt
            .CreateSolidColorBrush(&to_d2d_color(color), None)
            .map_err(|e| format!("CreateSolidColorBrush: {e}"))?;
        let rr = to_d2d_rounded(rect, radius);
        rt.DrawRoundedRectangle(&rr, &brush, width, None);
    }
    Ok(())
}

fn mask_api_key_display(draft: &str, saved: bool, focused: bool) -> (String, bool) {
    if !draft.is_empty() {
        let count = draft.chars().count();
        let prefix: String = draft.chars().take(6).collect();
        let masked = if count > 6 {
            format!("{prefix}{}", "•".repeat((count - 6).min(18)))
        } else {
            draft.to_string()
        };
        let suffix = if focused { "|" } else { "" };
        (format!("{masked}{suffix}"), false)
    } else if saved {
        (
            if focused {
                "Paste new OpenAI key (Ctrl+V)|".to_string()
            } else {
                "Saved in Credential Vault — click to replace".to_string()
            },
            true,
        )
    } else {
        (
            if focused {
                "Paste OpenAI API key (Ctrl+V)|".to_string()
            } else {
                "Click here & paste OpenAI API key (Ctrl+V)".to_string()
            },
            true,
        )
    }
}

/// Native Windows 11 Mica dialog window hosting Onboarding (`720x700`) or Settings (`700x520`).
pub struct ShellDialogWindow {
    hwnd: HWND,
    width: u32,
    height: u32,
    visible: bool,
}

impl ShellDialogWindow {
    pub fn create(title: &str, width: u32, height: u32, theme: ThemeConfig, show: bool) -> Result<Self, String> {
        register_shell_class();
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | if show { WS_VISIBLE } else { Default::default() };
        let mut adj = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        // SAFETY: computes outer window dimensions so client area is exactly `width x height`.
        unsafe {
            let _ = AdjustWindowRectEx(&mut adj, style, false, Default::default());
        }
        let outer_w = (adj.right - adj.left).max(width as i32);
        let outer_h = (adj.bottom - adj.top).max(height as i32);
        let work = primary_work_area();
        let x = (work.x + (work.w - outer_w as f32) * 0.5).max(work.x) as i32;
        let y = (work.y + (work.h - outer_h as f32) * 0.5).max(work.y) as i32;
        let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();

        // SAFETY: standard Win32 overlapped window creation.
        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            CreateWindowExW(
                Default::default(),
                SHELL_CLASS_NAME,
                PCWSTR(wide_title.as_ptr()),
                style,
                x,
                y,
                outer_w,
                outer_h,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("ShellDialogWindow CreateWindowExW: {e}"))?
        };
        apply_win11_style(hwnd, BackdropKind::Mica, theme.mode == ThemeMode::Dark);
        Ok(Self {
            hwnd,
            width,
            height,
            visible: show,
        })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn show(&mut self) {
        // SAFETY: shows and focuses the dialog window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
        self.visible = true;
    }

    pub fn hide(&mut self) {
        // SAFETY: hides the dialog window without destroying it.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
    }

    pub fn drain_events(&self) -> Vec<ShellWindowEvent> {
        take_shell_events(self.hwnd)
    }

    pub fn render_onboarding(
        &self,
        ctx: &D2dContext,
        state: &OnboardingVisualState,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        self.render_onboarding_interactive(ctx, state, "", false, theme)
    }

    pub fn render_onboarding_interactive(
        &self,
        ctx: &D2dContext,
        state: &OnboardingVisualState,
        key_draft: &str,
        key_focused: bool,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        let rt = ctx.create_hwnd_target(self.hwnd, self.width, self.height, BASE_DPI)?;
        let layout: OnboardingLayout = layout_onboarding(110.0);
        let hits = OnboardingHitAreas::compute();
        let palette = Palette::for_config(theme);
        // SAFETY: paired BeginDraw/EndDraw on valid HWND render target.
        unsafe {
            rt.BeginDraw();
            let rt_base: ID2D1RenderTarget = rt.clone().into();
            let res = (|| -> Result<(), String> {
                draw_onboarding(&rt_base, &ctx.factory, &ctx.dwrite, &layout, state, &palette)?;
                fill_rounded_local(&rt_base, hits.key_input, 6.0, palette.surface)?;
                stroke_rounded_local(
                    &rt_base,
                    hits.key_input,
                    6.0,
                    if key_focused {
                        palette.canopy
                    } else {
                        palette.hairline_strong
                    },
                    if key_focused { 1.4 } else { 0.9 },
                )?;
                let (display, is_placeholder) = mask_api_key_display(key_draft, state.has_saved_key, key_focused);
                draw_text(
                    &rt_base,
                    &ctx.dwrite,
                    &display,
                    hits.key_input.inset(8.0, 0.0),
                    Typography::CAPTION,
                    if is_placeholder { palette.ink3 } else { palette.ink },
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                fill_rounded_local(&rt_base, hits.save_key_btn, 6.0, palette.canopy)?;
                draw_text(
                    &rt_base,
                    &ctx.dwrite,
                    "Save Key",
                    hits.save_key_btn,
                    Typography::CAPTION,
                    Color::WHITE,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                Ok(())
            })();
            let end_res = rt.EndDraw(None, None);
            res?;
            end_res.map_err(|e| format!("Onboarding EndDraw: {e}"))
        }
    }

    pub fn render_settings(
        &self,
        ctx: &D2dContext,
        state: &SettingsVisualState,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        self.render_settings_interactive(ctx, state, "", false, theme)
    }

    pub fn render_settings_interactive(
        &self,
        ctx: &D2dContext,
        state: &SettingsVisualState,
        key_draft: &str,
        key_focused: bool,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        let rt = ctx.create_hwnd_target(self.hwnd, self.width, self.height, BASE_DPI)?;
        let layout: SettingsLayout = layout_settings();
        let hits = SettingsHitAreas::compute();
        let palette = Palette::for_config(theme);
        // SAFETY: paired BeginDraw/EndDraw on valid HWND render target.
        unsafe {
            rt.BeginDraw();
            let rt_base: ID2D1RenderTarget = rt.clone().into();
            let res = (|| -> Result<(), String> {
                draw_settings(&rt_base, &ctx.dwrite, &layout, state, &palette)?;

                // Top-right Close button.
                fill_rounded_local(&rt_base, hits.close_btn, 6.0, palette.surface_sunken)?;
                stroke_rounded_local(&rt_base, hits.close_btn, 6.0, palette.hairline_strong, 0.9)?;
                draw_text(
                    &rt_base,
                    &ctx.dwrite,
                    "Close",
                    hits.close_btn,
                    Typography::CAPTION,
                    palette.ink,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;

                // Interactive OpenAI API key input field + Save Key button inside Credential Manager card.
                fill_rounded_local(&rt_base, hits.key_input, 6.0, palette.surface)?;
                stroke_rounded_local(
                    &rt_base,
                    hits.key_input,
                    6.0,
                    if key_focused {
                        palette.canopy
                    } else {
                        palette.hairline_strong
                    },
                    if key_focused { 1.4 } else { 0.9 },
                )?;
                let (display, is_placeholder) = mask_api_key_display(key_draft, state.openai_key_saved, key_focused);
                draw_text(
                    &rt_base,
                    &ctx.dwrite,
                    &display,
                    hits.key_input.inset(8.0, 0.0),
                    Typography::CAPTION,
                    if is_placeholder { palette.ink3 } else { palette.ink },
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                fill_rounded_local(&rt_base, hits.save_key_btn, 6.0, palette.canopy)?;
                draw_text(
                    &rt_base,
                    &ctx.dwrite,
                    "Save Key",
                    hits.save_key_btn,
                    Typography::CAPTION,
                    Color::WHITE,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                Ok(())
            })();
            let end_res = rt.EndDraw(None, None);
            res?;
            end_res.map_err(|e| format!("Settings EndDraw: {e}"))
        }
    }
}

impl Drop for ShellDialogWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            remove_shell_events(self.hwnd);
            // SAFETY: destroys owned HWND.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn register_shell_class() {
    SHELL_CLASS_ONCE.call_once(|| {
        // SAFETY: registers the shell window class once per process.
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(shell_wndproc),
                hInstance: hinst,
                lpszClassName: SHELL_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        }
    });
}

unsafe extern "system" fn shell_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            // SAFETY: sets keyboard focus to the clicked shell window so WM_CHAR arrives here.
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
            push_shell_event(hwnd, ShellWindowEvent::LeftDown { x, y });
            return LRESULT(0);
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                push_shell_event(hwnd, ShellWindowEvent::Char(ch));
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            push_shell_event(hwnd, ShellWindowEvent::KeyDown { vk });
            return LRESULT(0);
        }
        WM_CLOSE => {
            // Hide dialog instead of destroying/exiting the app.
            // SAFETY: hides the window cleanly.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            push_shell_event(hwnd, ShellWindowEvent::CloseRequested);
            return LRESULT(0);
        }
        WM_EXITSIZEMOVE => {
            let mut rc = RECT::default();
            // SAFETY: queries updated screen coordinates after drag finishes.
            if unsafe { GetWindowRect(hwnd, &mut rc) }.is_ok() {
                push_shell_event(
                    hwnd,
                    ShellWindowEvent::Moved {
                        x: rc.left as f32,
                        y: rc.top as f32,
                    },
                );
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default Win32 message dispatch.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
