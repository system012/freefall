//! Native Windows 11 Mica/Acrylic windows: Skydive Command Bar, System Tray Popover,
//! Onboarding, Settings (with HKCU Run auto-start & Credential Manager helpers), and History.

use std::path::Path;
use std::sync::Once;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Dwm::{
    DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE, DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, RegisterClassExW,
    SPI_GETWORKAREA, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetWindowPos, ShowWindow, SystemParametersInfoW, WNDCLASSEXW, WS_CAPTION,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPED, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::cred::{CredStore, WinCredStore};
use crate::ui::layout::{
    CommandBarLayout, OnboardingLayout, PopoverContentFlags, PopoverLayout, Rect, SettingsLayout, layout_command_bar,
    layout_onboarding, layout_popover, layout_settings,
};
use crate::ui::theme::{BASE_DPI, Palette, ThemeConfig, ThemeMode};
use crate::win::d2d::{
    CommandBarVisualState, D2dContext, OnboardingVisualState, PopoverVisualState, SettingsVisualState,
    draw_command_bar, draw_onboarding, draw_popover, draw_settings, read_wic_bitmap_bgra,
};
use crate::win::overlay_win::present_layered_bgra;

static SHELL_CLASS_ONCE: Once = Once::new();
const SHELL_CLASS_NAME: PCWSTR = w!("FreefallShellWindow");
const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE_NAME: PCWSTR = w!("Freefall");
const PERSONALIZE_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");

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
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE;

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

    pub fn show(&mut self) {
        // SAFETY: shows command bar without stealing focus from active app.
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
            // SAFETY: destroys owned HWND.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

// ------------------------------------------------------------------ PopoverWindow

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

    pub fn show(&mut self) {
        // SAFETY: shows popover window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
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
            // SAFETY: destroys owned HWND.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

// ------------------------------------------------------------------ ShellDialogWindow (Onboarding / Settings)

/// Native Windows 11 Mica dialog window hosting Onboarding (`720x700`) or Settings (`700x520`).
pub struct ShellDialogWindow {
    hwnd: HWND,
    width: u32,
    height: u32,
}

impl ShellDialogWindow {
    pub fn create(title: &str, width: u32, height: u32, theme: ThemeConfig, show: bool) -> Result<Self, String> {
        register_shell_class();
        let work = primary_work_area();
        let x = (work.x + (work.w - width as f32) * 0.5).max(work.x) as i32;
        let y = (work.y + (work.h - height as f32) * 0.5).max(work.y) as i32;
        let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | if show { WS_VISIBLE } else { Default::default() };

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
                width as i32,
                height as i32,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("ShellDialogWindow CreateWindowExW: {e}"))?
        };
        apply_win11_style(hwnd, BackdropKind::Mica, theme.mode == ThemeMode::Dark);
        Ok(Self { hwnd, width, height })
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn render_onboarding(
        &self,
        ctx: &D2dContext,
        state: &OnboardingVisualState,
        theme: ThemeConfig,
    ) -> Result<(), String> {
        let rt = ctx.create_hwnd_target(self.hwnd, self.width, self.height, BASE_DPI)?;
        let layout: OnboardingLayout = layout_onboarding(110.0);
        let palette = Palette::for_config(theme);
        // SAFETY: paired BeginDraw/EndDraw on valid HWND render target.
        unsafe {
            rt.BeginDraw();
            let res = draw_onboarding(&rt.clone().into(), &ctx.factory, &ctx.dwrite, &layout, state, &palette);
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
        let rt = ctx.create_hwnd_target(self.hwnd, self.width, self.height, BASE_DPI)?;
        let layout: SettingsLayout = layout_settings();
        let palette = Palette::for_config(theme);
        // SAFETY: paired BeginDraw/EndDraw on valid HWND render target.
        unsafe {
            rt.BeginDraw();
            let res = draw_settings(&rt.clone().into(), &ctx.dwrite, &layout, state, &palette);
            let end_res = rt.EndDraw(None, None);
            res?;
            end_res.map_err(|e| format!("Settings EndDraw: {e}"))
        }
    }
}

impl Drop for ShellDialogWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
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
    // SAFETY: default Win32 message dispatch.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
