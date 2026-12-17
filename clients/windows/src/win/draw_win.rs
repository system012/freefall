//! Per-monitor topmost Guide/Draw click-through `DrawPanel`.
//!
//! - Z-ordered immediately below `OverlayPanel`.
//! - Dynamic `WS_EX_TRANSPARENT` toggled from `DrawBoard::should_be_click_through`.
//! - Hover shows `18x18` close `X`; left-click dismisses (`draw.event`), right-click opens
//!   context menu (`Erase this drawing`, `Erase drawings in this window`, `Erase all drawings`),
//!   single `Esc` clears all drawings.
//! - `WDA_EXCLUDEFROMCAPTURE` controlled independently by `draw_visible`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Once;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    MF_STRING, PostMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, TrackPopupMenu,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_KEYDOWN, WM_LBUTTONDOWN, WM_NULL, WM_RBUTTONDOWN, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

use crate::ui::draw::{DrawBoard, DrawEventPayload};
use crate::ui::layout::Rect;
use crate::ui::theme::{Palette, ThemeConfig};
use crate::win::d2d::{D2dContext, draw_draw_primitives, read_wic_bitmap_bgra};
use crate::win::overlay_win::{present_layered_bgra, primary_screen_rect, set_ws_ex_transparent};
use crate::win::shell_win::{dpi_scale, px_to_dip, window_dpi};

static DRAW_CLASS_ONCE: Once = Once::new();
const DRAW_CLASS_NAME: windows::core::PCWSTR = w!("FreefallDrawPanel");

const MENU_ERASE_ONE: usize = 101;
const MENU_ERASE_WINDOW: usize = 102;
const MENU_ERASE_ALL: usize = 103;

/// Raw Win32 input event captured in `draw_wndproc`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawWindowEvent {
    LeftDown { x: f32, y: f32 },
    RightDown { x: f32, y: f32 },
    KeyDown { vk: u16 },
}

thread_local! {
    static DRAW_EVENTS: RefCell<HashMap<isize, Vec<DrawWindowEvent>>> = RefCell::new(HashMap::new());
}

fn push_draw_event(hwnd: HWND, event: DrawWindowEvent) {
    DRAW_EVENTS.with(|map| {
        map.borrow_mut().entry(hwnd.0 as isize).or_default().push(event);
    });
}

fn take_draw_events(hwnd: HWND) -> Vec<DrawWindowEvent> {
    DRAW_EVENTS.with(|map| {
        map.borrow_mut()
            .get_mut(&(hwnd.0 as isize))
            .map(std::mem::take)
            .unwrap_or_default()
    })
}

fn remove_draw_events(hwnd: HWND) {
    DRAW_EVENTS.with(|map| {
        map.borrow_mut().remove(&(hwnd.0 as isize));
    });
}

/// Per-monitor topmost transparent drawing overlay z-ordered below `OverlayPanel`.
pub struct DrawPanel {
    hwnd: HWND,
    bounds: Rect,
    dpi: f32,
    click_through: bool,
    draw_visible: bool,
    hovered_id: Option<String>,
}

impl DrawPanel {
    pub fn create(bounds: Option<Rect>, draw_visible: bool) -> Result<Self, String> {
        register_draw_class();
        let rect = bounds.unwrap_or_else(primary_screen_rect);
        let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;

        // SAFETY: standard Win32 popup window creation with registered class.
        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            CreateWindowExW(
                ex_style,
                DRAW_CLASS_NAME,
                w!("Freefall Guide Overlay"),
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
            .map_err(|e| format!("DrawPanel CreateWindowExW: {e}"))?
        };

        let dpi = window_dpi(hwnd);
        let mut panel = Self {
            hwnd,
            bounds: rect,
            dpi,
            click_through: true,
            draw_visible,
            hovered_id: None,
        };
        panel.set_draw_visible(draw_visible)?;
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

    /// Logical DIP bounds of this drawing overlay (`0, 0, w_dip, h_dip`).
    pub fn bounds_dips(&self) -> Rect {
        Rect::new(
            0.0,
            0.0,
            px_to_dip(self.bounds.w, self.dpi),
            px_to_dip(self.bounds.h, self.dpi),
        )
    }

    pub fn drain_events(&self) -> Vec<DrawWindowEvent> {
        take_draw_events(self.hwnd)
    }

    pub fn hovered_id(&self) -> Option<&str> {
        self.hovered_id.as_deref()
    }

    /// Places `DrawPanel` immediately below `overlay_hwnd` in the topmost z-order.
    pub fn show_below(&self, overlay_hwnd: HWND) {
        // SAFETY: non-activating show + z-order placement directly beneath overlay_hwnd.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                self.hwnd,
                Some(overlay_hwnd),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn hide(&self) {
        // SAFETY: hides the draw overlay.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Controls `WDA_EXCLUDEFROMCAPTURE`: when `draw_visible == false`, excludes drawings from capture.
    pub fn set_draw_visible(&mut self, draw_visible: bool) -> Result<(), String> {
        let affinity = if draw_visible { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE };
        // SAFETY: valid HWND owned by this process.
        unsafe {
            SetWindowDisplayAffinity(self.hwnd, affinity)
                .map_err(|e| format!("DrawPanel SetWindowDisplayAffinity: {e}"))?;
        }
        self.draw_visible = draw_visible;
        Ok(())
    }

    /// Updates dynamic click-through (`WS_EX_TRANSPARENT`) and hover state from pointer `(px, py)`.
    pub fn update_hover(&mut self, board: &DrawBoard, px: f64, py: f64, t: f64) {
        let hit = board.hit_test(px, py, t);
        self.hovered_id = hit.map(|h| h.id);
        let want_click_through = board.should_be_click_through(px, py, t);
        if want_click_through != self.click_through {
            set_ws_ex_transparent(self.hwnd, want_click_through);
            self.click_through = want_click_through;
        }
    }

    /// Left-click dismisses the hovered shape or close `X` and emits a `draw.event` payload.
    pub fn handle_left_click(&mut self, board: &mut DrawBoard, px: f64, py: f64, t: f64) -> Option<DrawEventPayload> {
        let hit = board.hit_test(px, py, t)?;
        self.hovered_id = None;
        board.dismiss(&hit.id)
    }

    /// Single `Esc` clears all drawings and returns the `draw.event` payload.
    pub fn handle_escape(&mut self, board: &mut DrawBoard) -> Option<DrawEventPayload> {
        if board.is_empty() {
            return None;
        }
        self.hovered_id = None;
        Some(board.clear_all())
    }

    /// Right-click context menu (`Erase this drawing`, `Erase drawings in this window`, `Erase all drawings`).
    pub fn show_context_menu(&mut self, board: &mut DrawBoard, screen_pt: POINT, t: f64) -> Vec<DrawEventPayload> {
        self.dpi = window_dpi(self.hwnd);
        let hit_x = f64::from(px_to_dip(screen_pt.x as f32 - self.bounds.x, self.dpi));
        let hit_y = f64::from(px_to_dip(screen_pt.y as f32 - self.bounds.y, self.dpi));
        let hit = board.hit_test(hit_x, hit_y, t);
        // SAFETY: creates, displays, and destroys a standard Win32 popup menu.
        let choice = unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return Vec::new();
            };
            if hit.is_some() {
                let _ = AppendMenuW(menu, MF_STRING, MENU_ERASE_ONE, w!("Erase this drawing"));
                let _ = AppendMenuW(menu, MF_STRING, MENU_ERASE_WINDOW, w!("Erase drawings in this window"));
            }
            let _ = AppendMenuW(menu, MF_STRING, MENU_ERASE_ALL, w!("Erase all drawings"));
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
                screen_pt.x,
                screen_pt.y,
                Some(0),
                self.hwnd,
                None,
            );
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            cmd.0 as usize
        };
        match choice {
            MENU_ERASE_ONE => hit.and_then(|h| board.dismiss(&h.id)).into_iter().collect(),
            MENU_ERASE_WINDOW => {
                if let Some(h) = hit
                    && let Some(win_id) = board.items().iter().find(|i| i.id == h.id).and_then(|i| i.window_id)
                {
                    board.dismiss_window(win_id)
                } else {
                    Vec::new()
                }
            }
            MENU_ERASE_ALL => vec![board.clear_all()],
            _ => Vec::new(),
        }
    }

    /// Renders all active drawings on `board` into a premultiplied BGRA bitmap and presents via `UpdateLayeredWindow`.
    pub fn render(&self, ctx: &D2dContext, board: &DrawBoard, t: f64, theme: ThemeConfig) -> Result<(), String> {
        let dpi = window_dpi(self.hwnd);
        let w = self.bounds.w.max(1.0) as u32;
        let h = self.bounds.h.max(1.0) as u32;
        let (bitmap, rt) = ctx.create_wic_target(w, h, dpi)?;
        let palette = Palette::for_config(theme);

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
        let draw_res = draw_draw_primitives(
            &rt,
            &ctx.factory,
            &ctx.dwrite,
            board.items(),
            self.hovered_id.as_deref(),
            t,
            &palette,
        );
        // SAFETY: completes D2D draw batch.
        let end_res = unsafe { rt.EndDraw(None, None) };
        draw_res?;
        end_res.map_err(|e| format!("DrawPanel EndDraw: {e}"))?;

        let (bw, bh, pixels) = read_wic_bitmap_bgra(&bitmap)?;
        present_layered_bgra(self.hwnd, self.bounds.x as i32, self.bounds.y as i32, bw, bh, &pixels)
    }
}

impl Drop for DrawPanel {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            remove_draw_events(self.hwnd);
            // SAFETY: destroys the HWND owned by this DrawPanel.
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

fn register_draw_class() {
    DRAW_CLASS_ONCE.call_once(|| {
        // SAFETY: registers the DrawPanel window class once per process.
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(draw_wndproc),
                hInstance: hinst,
                lpszClassName: DRAW_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        }
    });
}

unsafe extern "system" fn draw_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let scale = dpi_scale(window_dpi(hwnd));
            let x = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;
            push_draw_event(hwnd, DrawWindowEvent::LeftDown { x, y });
            return LRESULT(0);
        }
        WM_RBUTTONDOWN => {
            let scale = dpi_scale(window_dpi(hwnd));
            let x = (lparam.0 & 0xFFFF) as i16 as f32 / scale;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32 / scale;
            push_draw_event(hwnd, DrawWindowEvent::RightDown { x, y });
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            push_draw_event(hwnd, DrawWindowEvent::KeyDown { vk });
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default Win32 message dispatch.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
