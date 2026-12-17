//! Per-monitor topmost transparent click-through Companion & ConfirmPill `OverlayPanel`.
//!
//! Security & UX invariants enforced here:
//! - `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED` (never steals focus).
//! - `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` toggleable by `let_model_see_freefall`.
//! - Dynamic hit-testing for `ConfirmPill` (`Cancel` / `Now`) and `LabelPill` (`Stop`).
//! - `GetMessageExtraInfo() == EVENT_TAG` guard drops agent-injected clicks/keys.
//! - `BuddyModel`'s 0.5 s settle window + `Return` key rejection + `Esc` cancel are preserved.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Once;

use freefall_client_core::safety::EVENT_TAG;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE, GetMessageExtraInfo,
    GetSystemMetrics, GetWindowLongPtrW, HWND_TOPMOST, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowDisplayAffinity,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    WM_KEYDOWN, WM_LBUTTONDOWN, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

use crate::ui::buddy::{BuddyFrame, BuddyModel, ConfirmKeyAction, ConfirmRejectReason};
use crate::ui::layout::{ConfirmPillLayout, LabelPillLayout, Rect, layout_confirm_pill, layout_label_pill};
use crate::ui::theme::{Palette, ThemeConfig};
use crate::win::d2d::{
    D2dContext, draw_confirm_pill, draw_drop_shape, draw_label_pill, draw_speech_bubble, read_wic_bitmap_bgra,
    set_rt_transform,
};
use crate::win::shell_win::{dpi_scale, px_to_dip, scale_dip_to_px, window_dpi};

static OVERLAY_CLASS_ONCE: Once = Once::new();
const OVERLAY_CLASS_NAME: windows::core::PCWSTR = w!("FreefallOverlayPanel");

/// Raw Win32 input event captured in `overlay_wndproc` together with its exact `GetMessageExtraInfo()` tag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OverlayWindowEvent {
    LeftDown { x: f32, y: f32, extra_info: i64 },
    KeyDown { vk: u16, extra_info: i64 },
}

thread_local! {
    static OVERLAY_EVENTS: RefCell<HashMap<isize, Vec<OverlayWindowEvent>>> = RefCell::new(HashMap::new());
}

fn push_overlay_event(hwnd: HWND, event: OverlayWindowEvent) {
    OVERLAY_EVENTS.with(|map| {
        map.borrow_mut().entry(hwnd.0 as isize).or_default().push(event);
    });
}

fn take_overlay_events(hwnd: HWND) -> Vec<OverlayWindowEvent> {
    OVERLAY_EVENTS.with(|map| {
        map.borrow_mut()
            .get_mut(&(hwnd.0 as isize))
            .map(std::mem::take)
            .unwrap_or_default()
    })
}

fn remove_overlay_events(hwnd: HWND) {
    OVERLAY_EVENTS.with(|map| {
        map.borrow_mut().remove(&(hwnd.0 as isize));
    });
}

/// Action produced when the user clicks an interactive pill on `OverlayPanel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    ConfirmApproved(String),
    ConfirmRejected(ConfirmRejectReason),
    ConfirmCancelled(String),
    StopRequested,
}

/// Topmost per-pixel alpha overlay window hosting the animated Drop, LabelPill,
/// ConfirmPill, and SpeechBubble.
pub struct OverlayPanel {
    hwnd: HWND,
    bounds: Rect,
    dpi: f32,
    click_through: bool,
    exclude_from_capture: bool,
    last_confirm_layout: Option<ConfirmPillLayout>,
    last_label_layout: Option<LabelPillLayout>,
    roi_origin_dip: (f32, f32),
}

impl OverlayPanel {
    /// Creates a topmost, non-activating, per-pixel alpha overlay window covering `bounds` (in physical px).
    pub fn create(bounds: Option<Rect>, let_model_see_freefall: bool) -> Result<Self, String> {
        register_overlay_class();
        let rect = bounds.unwrap_or_else(primary_screen_rect);
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;

        // SAFETY: standard Win32 popup window creation with registered class.
        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            CreateWindowExW(
                ex_style,
                OVERLAY_CLASS_NAME,
                w!("Freefall Companion"),
                WS_POPUP,
                rect.x as i32,
                rect.y as i32,
                rect.w.max(1.0) as i32,
                rect.h.max(1.0) as i32,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("OverlayPanel CreateWindowExW: {e}"))?
        };

        let dpi = window_dpi(hwnd);
        let mut panel = Self {
            hwnd,
            bounds: rect,
            dpi,
            click_through: true,
            exclude_from_capture: !let_model_see_freefall,
            last_confirm_layout: None,
            last_label_layout: None,
            roi_origin_dip: (0.0, 0.0),
        };
        panel.set_exclude_from_capture(!let_model_see_freefall)?;
        Ok(panel)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn dpi(&self) -> f32 {
        self.dpi
    }

    pub fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Logical DIP bounds of this overlay panel (`0, 0, w_dip, h_dip`).
    pub fn bounds_dips(&self) -> Rect {
        Rect::new(
            0.0,
            0.0,
            px_to_dip(self.bounds.w, self.dpi),
            px_to_dip(self.bounds.h, self.dpi),
        )
    }

    pub fn is_excluded_from_capture(&self) -> bool {
        self.exclude_from_capture
    }

    pub fn show(&self) {
        // SAFETY: SW_SHOWNOACTIVATE shows the overlay without stealing foreground focus.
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
    }

    pub fn hide(&self) {
        // SAFETY: hides the overlay window.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Toggles `WDA_EXCLUDEFROMCAPTURE` based on `exclude` (`!settings.let_model_see_freefall`).
    pub fn set_exclude_from_capture(&mut self, exclude: bool) -> Result<(), String> {
        let affinity = if exclude { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        // SAFETY: valid HWND owned by this process.
        unsafe {
            SetWindowDisplayAffinity(self.hwnd, affinity)
                .map_err(|e| format!("OverlayPanel SetWindowDisplayAffinity: {e}"))?;
        }
        self.exclude_from_capture = exclude;
        Ok(())
    }

    /// Dynamically toggles `WS_EX_TRANSPARENT` depending on whether the pointer `(px, py)`
    /// is over an interactive `ConfirmPill` or `LabelPill` Stop button.
    pub fn update_hit_test(&mut self, px: f32, py: f32, buddy: &mut BuddyModel, t: f64) {
        let over_confirm = self.last_confirm_layout.is_some_and(|l| l.pill.contains(px, py));
        if let Some(confirm) = buddy.confirm_mut() {
            confirm.set_hovered(over_confirm, t);
        }
        let over_stop = self.last_label_layout.is_some_and(|l| l.stop_btn.contains(px, py));
        let want_click_through = !(over_confirm || over_stop);
        if want_click_through != self.click_through {
            set_ws_ex_transparent(self.hwnd, want_click_through);
            self.click_through = want_click_through;
        }
    }

    /// Drains queued Win32 mouse/keyboard events captured by `overlay_wndproc`,
    /// translating client-relative pointer coordinates back to screen-panel DIPs.
    pub fn drain_events(&self) -> Vec<OverlayWindowEvent> {
        let (ox, oy) = self.roi_origin_dip;
        take_overlay_events(self.hwnd)
            .into_iter()
            .map(|ev| match ev {
                OverlayWindowEvent::LeftDown { x, y, extra_info } => OverlayWindowEvent::LeftDown {
                    x: x + ox,
                    y: y + oy,
                    extra_info,
                },
                other => other,
            })
            .collect()
    }

    /// Handles a mouse click at screen DIP `(px, py)` with strict `EVENT_TAG` + 0.5 s settle guards.
    pub fn handle_click(
        &self,
        px: f32,
        py: f32,
        buddy: &mut BuddyModel,
        t: f64,
        executor_posting: bool,
    ) -> Option<OverlayAction> {
        // SAFETY: GetMessageExtraInfo returns the current thread message's extra info tag.
        let extra_info = unsafe { GetMessageExtraInfo().0 as i64 };
        self.handle_click_with_extra(px, py, extra_info, buddy, t, executor_posting)
    }

    /// Handles a mouse click at screen DIP `(px, py)` using the `extra_info` captured in `overlay_wndproc`.
    pub fn handle_click_with_extra(
        &self,
        px: f32,
        py: f32,
        extra_info: i64,
        buddy: &mut BuddyModel,
        t: f64,
        executor_posting: bool,
    ) -> Option<OverlayAction> {
        if extra_info == EVENT_TAG {
            return Some(OverlayAction::ConfirmRejected(ConfirmRejectReason::InjectedInput));
        }

        if let Some(layout) = self.last_confirm_layout {
            if layout.cancel_btn.contains(px, py) {
                if let Some(reply) = buddy.cancel_confirm(t) {
                    return Some(OverlayAction::ConfirmCancelled(reply.confirm_id));
                }
            } else if layout.now_btn.contains(px, py) {
                return match buddy.approve_confirm(t, extra_info, executor_posting) {
                    Ok(reply) => Some(OverlayAction::ConfirmApproved(reply.confirm_id)),
                    Err(reason) => Some(OverlayAction::ConfirmRejected(reason)),
                };
            }
        }
        if let Some(layout) = self.last_label_layout
            && layout.stop_btn.contains(px, py)
        {
            return Some(OverlayAction::StopRequested);
        }
        None
    }

    /// Routes a key press (`vk`) to the active `ConfirmPill`: `Return` NEVER approves, `Esc` cancels.
    pub fn handle_key(&self, vk: u16, buddy: &mut BuddyModel, t: f64) -> ConfirmKeyAction {
        // SAFETY: reads extra info for current message to reject agent-injected keys.
        let extra_info = unsafe { GetMessageExtraInfo().0 as i64 };
        self.handle_key_with_extra(vk, extra_info, buddy, t)
    }

    /// Routes a key press (`vk`) with the `extra_info` captured in `overlay_wndproc`.
    pub fn handle_key_with_extra(&self, vk: u16, extra_info: i64, buddy: &mut BuddyModel, t: f64) -> ConfirmKeyAction {
        buddy.handle_confirm_key(vk, t, extra_info)
    }

    /// Renders `frame` using Direct2D into a tight premultiplied BGRA bitmap around the active
    /// companion elements (instead of a full-screen 4K surface every frame) and presents via `UpdateLayeredWindow`.
    pub fn render(&mut self, ctx: &D2dContext, frame: &BuddyFrame, theme: ThemeConfig) -> Result<(), String> {
        self.dpi = window_dpi(self.hwnd);
        let dip_bounds = self.bounds_dips();
        let palette = Palette::for_config(theme);

        self.last_confirm_layout = None;
        self.last_label_layout = None;

        // Compute layouts first so we can bound the layered surface tightly around what is drawn.
        let confirm_layout = frame.confirm.as_ref().map(|confirm| {
            let est_w = (confirm.summary.chars().count() as f32 * 7.2).clamp(60.0, 220.0);
            layout_confirm_pill(frame.center, dip_bounds, est_w)
        });
        let label_layout = if confirm_layout.is_none() {
            frame.label_text.as_ref().map(|label| {
                let est_w = (label.chars().count() as f32 * 7.2).clamp(36.0, 240.0);
                layout_label_pill(frame.center, dip_bounds, est_w)
            })
        } else {
            None
        };

        let cx = frame.center.x as f32;
        let cy = frame.center.y as f32;
        let pad = 64.0_f32;
        let mut min_x = cx - pad;
        let mut min_y = cy - pad;
        let mut max_x = cx + pad;
        let mut max_y = cy + pad;

        if let Some(l) = confirm_layout {
            min_x = min_x.min(l.pill.x - 16.0);
            min_y = min_y.min(l.pill.y - 16.0);
            max_x = max_x.max(l.pill.x + l.pill.w + 16.0);
            max_y = max_y.max(l.pill.y + l.pill.h + 16.0);
        }
        if let Some(l) = label_layout {
            min_x = min_x.min(l.pill.x - 16.0);
            min_y = min_y.min(l.pill.y - 16.0);
            max_x = max_x.max(l.pill.x + l.pill.w + 16.0);
            max_y = max_y.max(l.pill.y + l.pill.h + 16.0);
        }
        if frame.bubble.is_some() {
            min_x = min_x.min(cx - 220.0);
            min_y = min_y.min(cy - 180.0);
            max_x = max_x.max(cx + 220.0);
            max_y = max_y.max(cy + 80.0);
        }

        let roi_x = min_x.clamp(0.0, (dip_bounds.w - 1.0).max(0.0)).floor();
        let roi_y = min_y.clamp(0.0, (dip_bounds.h - 1.0).max(0.0)).floor();
        let roi_r = max_x.clamp(roi_x + 1.0, dip_bounds.w.max(1.0)).ceil();
        let roi_b = max_y.clamp(roi_y + 1.0, dip_bounds.h.max(1.0)).ceil();
        let w = scale_dip_to_px((roi_r - roi_x).max(1.0), self.dpi).max(1) as u32;
        let h = scale_dip_to_px((roi_b - roi_y).max(1.0), self.dpi).max(1) as u32;
        let dst_x = self.bounds.x as i32 + scale_dip_to_px(roi_x, self.dpi);
        let dst_y = self.bounds.y as i32 + scale_dip_to_px(roi_y, self.dpi);

        let (bitmap, rt) = ctx.create_wic_target(w, h, self.dpi)?;

        // SAFETY: paired BeginDraw/EndDraw on valid D2D render target.
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }
        set_rt_transform(&rt, [1.0, 0.0, 0.0, 1.0, -roi_x, -roi_y]);

        let draw_res = (|| -> Result<(), String> {
            draw_drop_shape(&rt, &ctx.factory, &ctx.dwrite, frame, &palette, theme)?;
            if let (Some(confirm), Some(layout)) = (&frame.confirm, confirm_layout) {
                draw_confirm_pill(&rt, &ctx.factory, &ctx.dwrite, &layout, confirm, &palette)?;
                self.last_confirm_layout = Some(layout);
            } else if let Some(layout) = label_layout {
                draw_label_pill(&rt, &ctx.dwrite, &layout, frame, &palette)?;
                self.last_label_layout = Some(layout);
            }
            if let Some(bubble) = &frame.bubble {
                draw_speech_bubble(&rt, &ctx.dwrite, frame.center, bubble, &palette)?;
            }
            Ok(())
        })();

        // SAFETY: completes D2D draw batch.
        let end_res = unsafe { rt.EndDraw(None, None) };
        draw_res?;
        end_res.map_err(|e| format!("OverlayPanel EndDraw: {e}"))?;

        let (bw, bh, pixels) = read_wic_bitmap_bgra(&bitmap)?;
        self.roi_origin_dip = (roi_x, roi_y);
        present_layered_bgra(self.hwnd, dst_x, dst_y, bw, bh, &pixels)
    }
}

impl Drop for OverlayPanel {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            remove_overlay_events(self.hwnd);
            // SAFETY: destroys the HWND owned by this OverlayPanel.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

pub(crate) fn primary_screen_rect() -> Rect {
    // SAFETY: GetSystemMetrics queries primary monitor dimensions.
    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN).max(1) as f32;
        let h = GetSystemMetrics(SM_CYSCREEN).max(1) as f32;
        Rect::new(0.0, 0.0, w, h)
    }
}

pub(crate) fn set_ws_ex_transparent(hwnd: HWND, enable: bool) {
    // SAFETY: updates extended window style without activating or moving the window.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_TRANSPARENT.0 as isize;
        let next = if enable { cur | bit } else { cur & !bit };
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// Presents a premultiplied 32bpp BGRA pixel buffer onto a `WS_EX_LAYERED` window via `UpdateLayeredWindow`.
pub(crate) fn present_layered_bgra(
    hwnd: HWND,
    dst_x: i32,
    dst_y: i32,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<(), String> {
    let expected = (width as usize) * (height as usize) * 4;
    if bgra.len() < expected || width == 0 || height == 0 {
        return Ok(());
    }
    // SAFETY: GDI DC and top-down DIBSection are created, blitted via UpdateLayeredWindow, and cleaned up.
    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection: {e}"))?;
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, expected);
        }
        let old = SelectObject(mem_dc, hbmp.into());
        let dst_pt = POINT { x: dst_x, y: dst_y };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: width as i32,
            cy: height as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let res = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&dst_pt),
            Some(&size),
            Some(mem_dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(mem_dc, old);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        res.map_err(|e| format!("UpdateLayeredWindow: {e}"))
    }
}

fn register_overlay_class() {
    OVERLAY_CLASS_ONCE.call_once(|| {
        // SAFETY: registers a simple Win32 window class once per process.
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(overlay_wndproc),
                hInstance: hinst,
                lpszClassName: OVERLAY_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        }
    });
}

unsafe extern "system" fn overlay_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let scale = dpi_scale(window_dpi(hwnd));
            let x = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;
            // SAFETY: reads extra info of the currently dispatched input message.
            let extra_info = unsafe { GetMessageExtraInfo().0 as i64 };
            push_overlay_event(hwnd, OverlayWindowEvent::LeftDown { x, y, extra_info });
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            // SAFETY: reads extra info of the currently dispatched input message.
            let extra_info = unsafe { GetMessageExtraInfo().0 as i64 };
            push_overlay_event(hwnd, OverlayWindowEvent::KeyDown { vk, extra_info });
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default Win32 message dispatch.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Helper to query window rect in screen coordinates (used by tests and anchor code).
pub fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rc = RECT::default();
    // SAFETY: valid out-pointer.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rc)
            .ok()
            .map(|()| rc)
    }
}
