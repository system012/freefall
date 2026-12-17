//! System Tray icon (`Shell_NotifyIconW`, `NOTIFYICON_VERSION_4`) with programmatically
//! generated high-DPI Drop `HICON` (theme ink when idle, Canopy orange `#FF6233` when active)
//! and right-click context menu.

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, HICON, ICONINFO, MF_CHECKED, MF_GRAYED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, PostMessageW, SM_CXSMICON, SetForegroundWindow, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu, WM_APP, WM_NULL,
};
use windows::core::w;

use crate::ui::layout::Rect;
use crate::ui::theme::{BASE_DPI, Color, Palette, ThemeConfig};
use crate::win::d2d::{D2dContext, create_drop_geometry, read_wic_bitmap_bgra, to_d2d_color};
use crate::win::shell_win::{dpi_scale, primary_monitor_dpi, primary_work_area};

/// Window message delivered to the tray owner HWND on tray icon events.
pub const WM_TRAY_ICON: u32 = WM_APP + 42;
const TRAY_ICON_UID: u32 = 1;

const ID_TOGGLE_POPOVER: usize = 1000;
const ID_OPEN_COMMAND_BAR: usize = 1001;
const ID_TOGGLE_LIVE: usize = 1002;
const ID_MODE_DRY_RUN: usize = 1010;
const ID_MODE_BACKGROUND: usize = 1011;
const ID_MODE_DRIVE: usize = 1012;
const ID_MODE_GUIDE: usize = 1013;
const ID_CLEAR_DRAWINGS: usize = 1020;
const ID_OPEN_HISTORY: usize = 1030;
const ID_OPEN_SETTINGS: usize = 1031;
const ID_CHECK_UPDATES: usize = 1032;
const ID_QUIT: usize = 1099;

/// Action chosen from the System Tray right-click context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenuAction {
    TogglePopover,
    OpenCommandBar,
    ToggleLive,
    SetMode(Mode),
    ClearDrawings,
    OpenHistory,
    OpenSettings,
    CheckUpdates,
    Quit,
}

/// Manages the Freefall notification-area icon and its dynamic Drop `HICON`.
pub struct TrayIcon {
    owner: HWND,
    icon: HICON,
    active: bool,
    installed: bool,
}

impl TrayIcon {
    /// Installs the tray icon on `owner` with a freshly rendered high-DPI Drop `HICON`.
    pub fn install(owner: HWND, ctx: &D2dContext, theme: ThemeConfig, active: bool) -> Result<Self, String> {
        let palette = Palette::for_config(theme);
        let icon = create_drop_hicon(ctx, &palette, active)?;
        let mut nid = make_nid(owner, icon, active);
        // SAFETY: valid NOTIFYICONDATAW structure owned by `owner`.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
        if !added {
            // SAFETY: destroy icon on failure.
            unsafe {
                let _ = DestroyIcon(icon);
            }
            return Err("Shell_NotifyIconW(NIM_ADD) failed".into());
        }
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: upgrades the icon to version 4 message semantics.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
        Ok(Self {
            owner,
            icon,
            active,
            installed: true,
        })
    }

    /// Updates the tray icon silhouette between idle (theme ink) and active (Canopy orange `#FF6233`).
    pub fn set_active(&mut self, ctx: &D2dContext, theme: ThemeConfig, active: bool) -> Result<(), String> {
        if self.active == active {
            return Ok(());
        }
        let palette = Palette::for_config(theme);
        let next_icon = create_drop_hicon(ctx, &palette, active)?;
        let nid = make_nid(self.owner, next_icon, active);
        // SAFETY: modifies existing tray icon and destroys old HICON.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            let _ = DestroyIcon(self.icon);
        }
        self.icon = next_icon;
        self.active = active;
        Ok(())
    }

    /// Re-registers the tray icon after Windows Explorer restarts (`TaskbarCreated`).
    pub fn reinstall(&mut self) -> bool {
        let mut nid = make_nid(self.owner, self.icon, self.active);
        // SAFETY: re-adds existing icon handle to the restarted shell taskbar.
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
        if added {
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            // SAFETY: restores version 4 semantics.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
            }
            self.installed = true;
        }
        added
    }

    /// Returns the tray icon's screen bounding rect in physical pixels for anchoring the Popover,
    /// falling back to the bottom-right corner of the primary work area if hidden in overflow.
    pub fn anchor_rect(&self) -> Rect {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.owner,
            uID: TRAY_ICON_UID,
            ..Default::default()
        };
        // SAFETY: queries shell for the icon's notification-area rectangle.
        let rc: Result<RECT, _> = unsafe { Shell_NotifyIconGetRect(&id) };
        if let Ok(r) = rc
            && r.right > r.left
            && r.bottom > r.top
        {
            return Rect::new(
                r.left as f32,
                r.top as f32,
                (r.right - r.left) as f32,
                (r.bottom - r.top) as f32,
            );
        }
        let work = primary_work_area();
        Rect::new(work.right() - 48.0, work.bottom() - 24.0, 24.0, 24.0)
    }

    /// Returns the tray icon's anchor rectangle converted into logical DIPs at `dpi`.
    pub fn anchor_rect_dips(&self, dpi: f32) -> Rect {
        let r = self.anchor_rect();
        let scale = dpi_scale(dpi);
        Rect::new(r.x / scale, r.y / scale, r.w / scale, r.h / scale)
    }

    /// Shows the System Tray right-click context menu at `pt` and returns the selected action.
    pub fn show_context_menu(
        &self,
        pt: POINT,
        live_on: bool,
        mode: Mode,
        drive_consent: bool,
    ) -> Option<TrayMenuAction> {
        // SAFETY: builds and tracks a native Win32 popup menu, destroying it on return.
        let choice = unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return None;
            };
            let Ok(mode_sub) = CreatePopupMenu() else {
                let _ = DestroyMenu(menu);
                return None;
            };

            let _ = AppendMenuW(
                mode_sub,
                MF_STRING | if mode == Mode::DryRun { MF_CHECKED } else { MF_UNCHECKED },
                ID_MODE_DRY_RUN,
                w!("Dry-run"),
            );
            let _ = AppendMenuW(
                mode_sub,
                MF_STRING
                    | if mode == Mode::Background {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    },
                ID_MODE_BACKGROUND,
                w!("Background"),
            );
            let drive_flags = MF_STRING
                | if mode == Mode::Drive { MF_CHECKED } else { MF_UNCHECKED }
                | if drive_consent {
                    windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS(0)
                } else {
                    MF_GRAYED
                };
            let _ = AppendMenuW(mode_sub, drive_flags, ID_MODE_DRIVE, w!("Drive"));
            let _ = AppendMenuW(
                mode_sub,
                MF_STRING | if mode == Mode::Guide { MF_CHECKED } else { MF_UNCHECKED },
                ID_MODE_GUIDE,
                w!("Guide"),
            );

            let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE_POPOVER, w!("Open Freefall"));
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                ID_OPEN_COMMAND_BAR,
                w!("Open Command Bar\tCtrl+Alt+Space"),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING | if live_on { MF_CHECKED } else { MF_UNCHECKED },
                ID_TOGGLE_LIVE,
                w!("Live Mode"),
            );
            let _ = AppendMenuW(menu, MF_POPUP, mode_sub.0 as usize, w!("Mode"));
            let _ = AppendMenuW(menu, MF_STRING, ID_CLEAR_DRAWINGS, w!("Clear Screen Drawings\tEsc"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, ID_OPEN_HISTORY, w!("History…"));
            let _ = AppendMenuW(menu, MF_STRING, ID_OPEN_SETTINGS, w!("Settings…"));
            let _ = AppendMenuW(menu, MF_STRING, ID_CHECK_UPDATES, w!("Check for Updates…"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit Freefall"));

            let _ = SetForegroundWindow(self.owner);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                pt.x,
                pt.y,
                Some(0),
                self.owner,
                None,
            );
            // Microsoft TrackPopupMenu requirement so clicking outside reliably dismisses the menu.
            let _ = PostMessageW(Some(self.owner), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            cmd.0 as usize
        };

        match choice {
            ID_TOGGLE_POPOVER => Some(TrayMenuAction::TogglePopover),
            ID_OPEN_COMMAND_BAR => Some(TrayMenuAction::OpenCommandBar),
            ID_TOGGLE_LIVE => Some(TrayMenuAction::ToggleLive),
            ID_MODE_DRY_RUN => Some(TrayMenuAction::SetMode(Mode::DryRun)),
            ID_MODE_BACKGROUND => Some(TrayMenuAction::SetMode(Mode::Background)),
            ID_MODE_DRIVE if drive_consent => Some(TrayMenuAction::SetMode(Mode::Drive)),
            ID_MODE_GUIDE => Some(TrayMenuAction::SetMode(Mode::Guide)),
            ID_CLEAR_DRAWINGS => Some(TrayMenuAction::ClearDrawings),
            ID_OPEN_HISTORY => Some(TrayMenuAction::OpenHistory),
            ID_OPEN_SETTINGS => Some(TrayMenuAction::OpenSettings),
            ID_CHECK_UPDATES => Some(TrayMenuAction::CheckUpdates),
            ID_QUIT => Some(TrayMenuAction::Quit),
            _ => None,
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.installed {
            let nid = make_nid(self.owner, self.icon, self.active);
            // SAFETY: removes tray icon and releases HICON.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let _ = DestroyIcon(self.icon);
            }
            self.installed = false;
        }
    }
}

fn make_nid(owner: HWND, icon: HICON, active: bool) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: owner,
        uID: TRAY_ICON_UID,
        uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: icon,
        ..Default::default()
    };
    let tip = if active {
        "Freefall — Active"
    } else {
        "Freefall — Ready"
    };
    for (dst, src) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
        *dst = src;
    }
    nid
}

/// Programmatically renders a crisp DPI-matched Drop silhouette `HICON` via Direct2D.
/// Uses Canopy orange (`#FF6233`) when active, or theme-adaptive ink when idle.
pub fn create_drop_hicon(ctx: &D2dContext, palette: &Palette, active: bool) -> Result<HICON, String> {
    let dpi = primary_monitor_dpi();
    // SAFETY: queries native small-icon pixel metric for the primary display DPI.
    let metric = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi.round().max(BASE_DPI) as u32) };
    let size = if metric > 0 { metric.max(16) as u32 } else { 32u32 };
    let (bitmap, rt) = ctx.create_wic_target(size, size, BASE_DPI)?;
    let geom = create_drop_geometry(&ctx.factory)?;
    let fill_col = if active { Color::from_hex(0xFF6233) } else { palette.ink };

    // SAFETY: paired BeginDraw/EndDraw rendering the 28x28 Drop scaled to 32x32.
    unsafe {
        let brush = rt
            .CreateSolidColorBrush(&to_d2d_color(fill_col), None)
            .map_err(|e| format!("tray brush: {e}"))?;
        let stroke = rt
            .CreateSolidColorBrush(&to_d2d_color(Color::WHITE.with_alpha(0.9)), None)
            .map_err(|e| format!("tray stroke: {e}"))?;
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
        let scale = size as f32 / 28.0;
        crate::win::d2d::set_rt_transform(&rt, [scale, 0.0, 0.0, scale, 0.0, 0.0]);
        rt.FillGeometry(&geom, &brush, None);
        rt.DrawGeometry(&geom, &stroke, 1.4, None);
        rt.EndDraw(None, None).map_err(|e| format!("tray EndDraw: {e}"))?;
    }

    let (w, h, bgra) = read_wic_bitmap_bgra(&bitmap)?;
    bgra_to_hicon(w, h, &bgra)
}

fn bgra_to_hicon(width: u32, height: u32, bgra: &[u8]) -> Result<HICON, String> {
    // SAFETY: creates a 32bpp DIB color bitmap + monochrome mask, builds HICON, frees GDI bitmaps.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color_bmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("tray CreateDIBSection: {e}"))?;
        if !bits.is_null() {
            let n = (width as usize) * (height as usize) * 4;
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, n.min(bgra.len()));
        }
        let mask_bmp = CreateBitmap(width as i32, height as i32, 1, 1, None);
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info).map_err(|e| format!("CreateIconIndirect: {e}"));
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        icon
    }
}
