//! Direct2D 1.1, DirectWrite, WIC, and D3D11 (with WARP fallback) rendering backend.
//!
//! Provides both:
//! - Deterministic offscreen `IWICBitmap` rendering + PNG encoding (works on headless CI
//!   with zero GPU required).
//! - Reusable vector component renderers for every Skydive/Freefall UI surface:
//!   Drop companion, LabelPill, ConfirmPill, SpeechBubble, CommandBar, Tray Popover,
//!   Guide/Draw primitives, Onboarding, and Settings.

use std::f32::consts::PI;

use freefall_client_core::lines::DrawShape;
use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HGLOBAL, HWND};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_CUSTOM,
    D2D1_DASH_STYLE_SOLID, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
    D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS, D2D1_LINE_JOIN_ROUND,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES1, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, D2D1CreateFactory, ID2D1Factory1, ID2D1HwndRenderTarget,
    ID2D1LinearGradientBrush, ID2D1PathGeometry, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICBitmapFrameEncode,
    IWICImagingFactory, WICBitmapCacheOnLoad, WICBitmapEncoderNoCache, WICBitmapLockRead, WICRect,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, IPropertyBag2};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
use windows::core::{GUID, HSTRING, Interface};

use crate::ui::app_state::{
    AppSettings, CaptureScopeSetting, DayGroup, PointerTolerance, StepRecord, StepStatus, SttEngine, TaskRecord,
    TaskStatus, TtsEngine,
};
use crate::ui::buddy::{BuddyFrame, BuddyState, ConfirmFrame, DROP_HOTSPOT, SpeechBubbleFrame, SpeechBubbleKind};
use crate::ui::draw::DrawItem;
use crate::ui::flight::FlightSpeed;
use crate::ui::layout::{
    CommandBarLayout, ConfirmPillLayout, HistoryLayout, LabelPillLayout, OnboardingLayout, PopoverLayout, Rect,
    SettingsLayout,
};
use crate::ui::onboarding::{OnboardingStep, OnboardingTab, PermissionFocus, ProviderId};
use crate::ui::theme::{
    BASE_DPI, Color, Palette, Point2D, RADIUS_ANSWER_CARD, RADIUS_BUBBLE, RADIUS_INPUT, RADIUS_NOTE_CARD,
    RADIUS_POPOVER, TextStyle, ThemeConfig, Typography,
};

fn d2d_err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("d2d: {what}: {e}")
}

/// Shared Direct2D 1.1 + DirectWrite + WIC + D3D11 (Hardware -> WARP fallback) context.
pub struct D2dContext {
    pub factory: ID2D1Factory1,
    pub dwrite: IDWriteFactory,
    pub wic: IWICImagingFactory,
    pub d3d_device: Option<ID3D11Device>,
    pub d3d_is_warp: bool,
}

impl D2dContext {
    /// Creates factories and attempts D3D11 Hardware -> WARP initialization.
    /// COM must already be initialized on the calling thread (`win::init`).
    pub fn new() -> Result<Self, String> {
        // SAFETY: COM is initialized; factory creation uses standard Win32 entrypoints.
        unsafe {
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(d2d_err("D2D1CreateFactory"))?;
            let dwrite: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(d2d_err("DWriteCreateFactory"))?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(d2d_err("WICImagingFactory"))?;

            let (d3d_device, d3d_is_warp) = create_d3d11_device_with_warp_fallback();
            Ok(Self {
                factory,
                dwrite,
                wic,
                d3d_device,
                d3d_is_warp,
            })
        }
    }

    /// Creates an offscreen 32bpp premultiplied BGRA `IWICBitmap` and a Direct2D render target
    /// backed by it. Works deterministically on headless CI without a GPU.
    pub fn create_wic_target(
        &self,
        width: u32,
        height: u32,
        dpi: f32,
    ) -> Result<(IWICBitmap, ID2D1RenderTarget), String> {
        let w = width.max(1);
        let h = height.max(1);
        let dpi = dpi.max(BASE_DPI);
        // SAFETY: all COM pointers are valid for the duration of each call.
        unsafe {
            let bitmap = self
                .wic
                .CreateBitmap(w, h, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)
                .map_err(d2d_err("CreateBitmap"))?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            };
            let rt = self
                .factory
                .CreateWicBitmapRenderTarget(&bitmap, &props)
                .map_err(d2d_err("CreateWicBitmapRenderTarget"))?;
            Ok((bitmap, rt))
        }
    }

    /// Creates an `ID2D1HwndRenderTarget` for native Win32 shell windows.
    pub fn create_hwnd_target(
        &self,
        hwnd: HWND,
        width: u32,
        height: u32,
        dpi: f32,
    ) -> Result<ID2D1HwndRenderTarget, String> {
        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi.max(BASE_DPI),
            dpiY: dpi.max(BASE_DPI),
            ..Default::default()
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U {
                width: width.max(1),
                height: height.max(1),
            },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        // SAFETY: hwnd is a valid window owned by the caller.
        unsafe {
            self.factory
                .CreateHwndRenderTarget(&rt_props, &hwnd_props)
                .map_err(d2d_err("CreateHwndRenderTarget"))
        }
    }
}

/// Attempts D3D11 hardware device creation and falls back to WARP software rasterizer.
fn create_d3d11_device_with_warp_fallback() -> (Option<ID3D11Device>, bool) {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    for (driver, is_warp) in [(D3D_DRIVER_TYPE_HARDWARE, false), (D3D_DRIVER_TYPE_WARP, true)] {
        let mut dev: Option<ID3D11Device> = None;
        // SAFETY: standard D3D11 device creation with valid slices and out-pointer.
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
        };
        if hr.is_ok()
            && let Some(device) = dev
        {
            return (Some(device), is_warp);
        }
    }
    (None, false)
}

/// Encodes an `IWICBitmap` (32bppPBGRA) into valid PNG bytes using Windows Imaging Component.
pub fn encode_wic_bitmap_png(wic: &IWICImagingFactory, bitmap: &IWICBitmap) -> Result<Vec<u8>, String> {
    // SAFETY: COM pointers and stream handles are scoped and dropped cleanly.
    unsafe {
        let mut width = 0u32;
        let mut height = 0u32;
        bitmap.GetSize(&mut width, &mut height).map_err(d2d_err("GetSize"))?;

        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).map_err(d2d_err("CreateStreamOnHGlobal"))?;
        let encoder = wic
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .map_err(d2d_err("CreateEncoder(PNG)"))?;
        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(d2d_err("encoder.Initialize"))?;

        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut props: Option<IPropertyBag2> = None;
        encoder
            .CreateNewFrame(&mut frame, &mut props)
            .map_err(d2d_err("CreateNewFrame"))?;
        let frame = frame.ok_or("d2d: PNG encoder returned no frame")?;
        frame.Initialize(props.as_ref()).map_err(d2d_err("frame.Initialize"))?;
        frame.SetSize(width, height).map_err(d2d_err("frame.SetSize"))?;
        let mut pixel_format: GUID = GUID_WICPixelFormat32bppPBGRA;
        frame
            .SetPixelFormat(&mut pixel_format)
            .map_err(d2d_err("frame.SetPixelFormat"))?;
        frame
            .WriteSource(bitmap, std::ptr::null())
            .map_err(d2d_err("frame.WriteSource"))?;
        frame.Commit().map_err(d2d_err("frame.Commit"))?;
        encoder.Commit().map_err(d2d_err("encoder.Commit"))?;

        let mut stat = STATSTG::default();
        stream
            .Stat(&mut stat, STATFLAG_NONAME)
            .map_err(d2d_err("stream.Stat"))?;
        let len = usize::try_from(stat.cbSize).map_err(|_| "d2d: PNG too large")?;
        stream.Seek(0, STREAM_SEEK_SET, None).map_err(d2d_err("stream.Seek"))?;
        let mut out = vec![0u8; len];
        let mut read = 0u32;
        stream
            .Read(out.as_mut_ptr().cast(), len as u32, Some(&mut read))
            .ok()
            .map_err(d2d_err("stream.Read"))?;
        out.truncate(read as usize);
        if out.len() < 8 || out[..8] != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
            return Err("d2d: WIC PNG encoder did not emit PNG signature".into());
        }
        Ok(out)
    }
}

/// Copies the premultiplied BGRA pixel buffer from an `IWICBitmap`.
pub fn read_wic_bitmap_bgra(bitmap: &IWICBitmap) -> Result<(u32, u32, Vec<u8>), String> {
    // SAFETY: lock lifetime covers the slice copy and drops immediately afterward.
    unsafe {
        let mut width = 0u32;
        let mut height = 0u32;
        bitmap.GetSize(&mut width, &mut height).map_err(d2d_err("GetSize"))?;
        let rc = WICRect {
            X: 0,
            Y: 0,
            Width: width as i32,
            Height: height as i32,
        };
        let lock = bitmap
            .Lock(&rc, WICBitmapLockRead.0 as u32)
            .map_err(d2d_err("bitmap.Lock"))?;
        let stride = lock.GetStride().map_err(d2d_err("GetStride"))?;
        let mut buf_size = 0u32;
        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        lock.GetDataPointer(&mut buf_size, &mut data_ptr)
            .map_err(d2d_err("GetDataPointer"))?;
        if data_ptr.is_null() {
            return Err("d2d: null pixel buffer".into());
        }
        let row_bytes = (width as usize) * 4;
        let stride = stride as usize;
        let src = std::slice::from_raw_parts(data_ptr, buf_size as usize);
        let mut out = vec![0u8; row_bytes * (height as usize)];
        for y in 0..height as usize {
            let s0 = y * stride;
            let d0 = y * row_bytes;
            if s0 + row_bytes <= src.len() {
                out[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
            }
        }
        Ok((width, height, out))
    }
}

// ------------------------------------------------------------------ D2D / DWrite conversion helpers

pub fn to_d2d_color(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

pub fn to_d2d_rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.right(),
        bottom: r.bottom(),
    }
}

pub fn to_d2d_rounded(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: to_d2d_rect(r),
        radiusX: radius,
        radiusY: radius,
    }
}

macro_rules! pt {
    ($x:expr, $y:expr) => {{
        let mut p = D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

macro_rules! mat3x2 {
    ($m:expr) => {{
        let arr: [f32; 6] = $m;
        let mut mat = D2D1_LAYER_PARAMETERS::default().maskTransform;
        mat.M11 = arr[0];
        mat.M12 = arr[1];
        mat.M21 = arr[2];
        mat.M22 = arr[3];
        mat.M31 = arr[4];
        mat.M32 = arr[5];
        mat
    }};
}

/// Sets the 2D affine transform `[m11, m12, m21, m22, m31, m32]` on a Direct2D render target.
pub fn set_rt_transform(rt: &ID2D1RenderTarget, m: [f32; 6]) {
    let mat = mat3x2!(m);
    // SAFETY: valid render target and affine matrix.
    unsafe {
        rt.SetTransform(&mat);
    }
}

/// Reads the current 2D affine transform `[m11, m12, m21, m22, m31, m32]` from a Direct2D render target.
pub fn get_rt_transform(rt: &ID2D1RenderTarget) -> [f32; 6] {
    let mut mat = mat3x2!(matrix_identity());
    // SAFETY: valid render target and out-pointer.
    unsafe {
        rt.GetTransform(&mut mat);
    }
    [mat.M11, mat.M12, mat.M21, mat.M22, mat.M31, mat.M32]
}

fn solid_brush(rt: &ID2D1RenderTarget, color: Color) -> Result<ID2D1SolidColorBrush, String> {
    // SAFETY: rt is a valid D2D render target.
    unsafe {
        rt.CreateSolidColorBrush(&to_d2d_color(color), None)
            .map_err(d2d_err("CreateSolidColorBrush"))
    }
}

fn linear_gradient_brush(
    rt: &ID2D1RenderTarget,
    start: (f32, f32),
    end: (f32, f32),
    stops: &[(f32, Color)],
) -> Result<ID2D1LinearGradientBrush, String> {
    let d2d_stops: Vec<D2D1_GRADIENT_STOP> = stops
        .iter()
        .map(|&(pos, col)| D2D1_GRADIENT_STOP {
            position: pos,
            color: to_d2d_color(col),
        })
        .collect();
    // SAFETY: d2d_stops slice stays alive during CreateGradientStopCollection.
    unsafe {
        let collection = rt
            .CreateGradientStopCollection(&d2d_stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
            .map_err(d2d_err("CreateGradientStopCollection"))?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: pt!(start.0, start.1),
            endPoint: pt!(end.0, end.1),
        };
        rt.CreateLinearGradientBrush(&props, None, &collection)
            .map_err(d2d_err("CreateLinearGradientBrush"))
    }
}

fn round_stroke_style(factory: &ID2D1Factory1, dashed: bool) -> Result<ID2D1StrokeStyle, String> {
    let props = D2D1_STROKE_STYLE_PROPERTIES1 {
        startCap: D2D1_CAP_STYLE_ROUND,
        endCap: D2D1_CAP_STYLE_ROUND,
        dashCap: D2D1_CAP_STYLE_ROUND,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 4.0,
        dashStyle: if dashed {
            D2D1_DASH_STYLE_CUSTOM
        } else {
            D2D1_DASH_STYLE_SOLID
        },
        ..Default::default()
    };
    let dashes = [4.0f32, 4.0f32];
    // SAFETY: factory is valid; dashes slice is passed only when dashed is true.
    unsafe {
        factory
            .CreateStrokeStyle(&props, if dashed { Some(&dashes) } else { None })
            .map(Into::into)
            .map_err(d2d_err("CreateStrokeStyle"))
    }
}

pub fn create_text_format(
    dwrite: &IDWriteFactory,
    style: TextStyle,
    align: DWRITE_TEXT_ALIGNMENT,
    valign: DWRITE_PARAGRAPH_ALIGNMENT,
    wrap: bool,
) -> Result<IDWriteTextFormat, String> {
    let family = HSTRING::from(style.family);
    let locale = HSTRING::from("en-US");
    // SAFETY: DirectWrite factory call with valid HSTRING pointers.
    unsafe {
        let fmt = dwrite
            .CreateTextFormat(
                &family,
                None,
                DWRITE_FONT_WEIGHT(style.weight as i32),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                style.size_dip,
                &locale,
            )
            .or_else(|_| {
                let fallback = HSTRING::from(style.fallback);
                dwrite.CreateTextFormat(
                    &fallback,
                    None,
                    DWRITE_FONT_WEIGHT(style.weight as i32),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    style.size_dip,
                    &locale,
                )
            })
            .map_err(d2d_err("CreateTextFormat"))?;
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(valign);
        let _ = fmt.SetWordWrapping(if wrap {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        });
        Ok(fmt)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn draw_text(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    text: &str,
    rect: Rect,
    style: TextStyle,
    color: Color,
    align: DWRITE_TEXT_ALIGNMENT,
    valign: DWRITE_PARAGRAPH_ALIGNMENT,
    wrap: bool,
) -> Result<(), String> {
    if text.is_empty() || rect.w <= 0.5 || rect.h <= 0.5 {
        return Ok(());
    }
    let fmt = create_text_format(dwrite, style, align, valign, wrap)?;
    let brush = solid_brush(rt, color)?;
    let wide: Vec<u16> = text.encode_utf16().collect();
    let d2d_rect = to_d2d_rect(rect);
    // SAFETY: wide slice, text format, and brush remain alive for DrawText.
    unsafe {
        rt.DrawText(
            &wide,
            &fmt,
            &d2d_rect,
            &brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    Ok(())
}

fn fill_rounded(rt: &ID2D1RenderTarget, rect: Rect, radius: f32, color: Color) -> Result<(), String> {
    let brush = solid_brush(rt, color)?;
    let rr = to_d2d_rounded(rect, radius);
    // SAFETY: valid render target and brush.
    unsafe {
        rt.FillRoundedRectangle(&rr, &brush);
    }
    Ok(())
}

fn stroke_rounded(rt: &ID2D1RenderTarget, rect: Rect, radius: f32, color: Color, width: f32) -> Result<(), String> {
    let brush = solid_brush(rt, color)?;
    let rr = to_d2d_rounded(rect, radius);
    // SAFETY: valid render target and brush.
    unsafe {
        rt.DrawRoundedRectangle(&rr, &brush, width, None);
    }
    Ok(())
}

fn fill_circle(rt: &ID2D1RenderTarget, cx: f32, cy: f32, r: f32, color: Color) -> Result<(), String> {
    let brush = solid_brush(rt, color)?;
    let ell = D2D1_ELLIPSE {
        point: pt!(cx, cy),
        radiusX: r,
        radiusY: r,
    };
    // SAFETY: valid render target and brush.
    unsafe {
        rt.FillEllipse(&ell, &brush);
    }
    Ok(())
}

fn stroke_circle(rt: &ID2D1RenderTarget, cx: f32, cy: f32, r: f32, color: Color, width: f32) -> Result<(), String> {
    let brush = solid_brush(rt, color)?;
    let ell = D2D1_ELLIPSE {
        point: pt!(cx, cy),
        radiusX: r,
        radiusY: r,
    };
    // SAFETY: valid render target and brush.
    unsafe {
        rt.DrawEllipse(&ell, &brush, width, None);
    }
    Ok(())
}

/// Matrix helper for 2D rotation (degrees) around `(cx, cy)`.
fn matrix_rotate(deg: f32, cx: f32, cy: f32) -> [f32; 6] {
    let rad = deg.to_radians();
    let c = rad.cos();
    let s = rad.sin();
    [c, s, -s, c, cx - c * cx + s * cy, cy - s * cx - c * cy]
}

/// Matrix helper for 2D scale around `(cx, cy)`.
fn matrix_scale(sx: f32, sy: f32, cx: f32, cy: f32) -> [f32; 6] {
    [sx, 0.0, 0.0, sy, cx - sx * cx, cy - sy * cy]
}

fn matrix_translate(tx: f32, ty: f32) -> [f32; 6] {
    [1.0, 0.0, 0.0, 1.0, tx, ty]
}

fn matrix_mul(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn matrix_identity() -> [f32; 6] {
    [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
}

// ------------------------------------------------------------------ Exact 28x28 DropShape Geometry

/// Constructs the exact 28x28 DIP `DropShape` vector path (hotspot at `(3, 3)`):
/// Move `(3, 3)` -> Line `(18.43, 7.34)` -> Arc center `(16, 16)` radius `9` to `(7.34, 18.43)` -> Close.
pub fn create_drop_geometry(factory: &ID2D1Factory1) -> Result<ID2D1PathGeometry, String> {
    // SAFETY: standard D2D path geometry sink construction.
    unsafe {
        let geom = factory.CreatePathGeometry().map_err(d2d_err("CreatePathGeometry"))?;
        let sink = geom.Open().map_err(d2d_err("PathGeometry.Open"))?;
        sink.BeginFigure(pt!(3.0, 3.0), D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLine(pt!(18.43, 7.34));
        sink.AddArc(&D2D1_ARC_SEGMENT {
            point: pt!(7.34, 18.43),
            size: D2D_SIZE_F {
                width: 9.0,
                height: 9.0,
            },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: D2D1_ARC_SIZE_LARGE,
        });
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close().map_err(d2d_err("PathSink.Close"))?;
        Ok(geom.into())
    }
}

/// Renders a mini Drop brand mark at `rect` (used in Popover header and Onboarding).
pub fn draw_drop_mark(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    rect: Rect,
    palette: &Palette,
) -> Result<(), String> {
    let geom = create_drop_geometry(factory)?;
    let sx = rect.w / 28.0;
    let sy = rect.h / 28.0;
    let xform = [sx, 0.0, 0.0, sy, rect.x, rect.y];
    let grad = linear_gradient_brush(
        rt,
        (3.0, 3.0),
        (25.0, 25.0),
        &[
            (0.0, palette.canopy_hi),
            (0.5, palette.canopy),
            (1.0, palette.canopy_deep),
        ],
    )?;
    let stroke = solid_brush(rt, Color::WHITE.with_alpha(0.95))?;
    // SAFETY: saves and restores render target transform around Fill/DrawGeometry.
    unsafe {
        let prev = get_rt_transform(rt);
        set_rt_transform(rt, matrix_mul(xform, prev));
        rt.FillGeometry(&geom, &grad, None);
        rt.DrawGeometry(&geom, &stroke, 1.6, None);
        set_rt_transform(rt, prev);
    }
    Ok(())
}

/// Renders the animated Companion ("The Drop") for a deterministic [`BuddyFrame`]:
/// flight trail, landing ripple, listening rings, done burst, Drop body gradient,
/// Thinking shimmer band, specular highlight, border, and state inner glyph.
pub fn draw_drop_shape(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    frame: &BuddyFrame,
    palette: &Palette,
    theme: ThemeConfig,
) -> Result<(), String> {
    if !frame.visible {
        return Ok(());
    }

    // 1. Flight 12-dot fading trail (behind Drop).
    for dot in &frame.trail {
        let r = (dot.diameter * 0.5) as f32;
        fill_circle(
            rt,
            dot.pos.x as f32,
            dot.pos.y as f32,
            r,
            palette.canopy.with_alpha(dot.alpha),
        )?;
    }

    // 2. Landing click ripple.
    if let Some(rip) = frame.ripple {
        let r = (rip.base_diameter * 0.5 * rip.scale) as f32;
        stroke_circle(
            rt,
            rip.center.x as f32,
            rip.center.y as f32,
            r,
            palette.canopy.with_alpha(rip.alpha),
            rip.stroke_width as f32,
        )?;
    }

    let cx = (frame.center.x + frame.shake_x) as f32;
    let cy = (frame.center.y + frame.breath_offset_y) as f32;
    let origin_x = cx - DROP_HOTSPOT.0 as f32;
    let origin_y = cy - DROP_HOTSPOT.1 as f32;
    let body_cx = origin_x + 16.0;
    let body_cy = origin_y + 16.0;

    // 3. Listening audio-reactive concentric rings centered at Drop belly (16, 16).
    for ring in frame.listening_rings.iter().flatten() {
        let r = (ring.base_diameter * 0.5 * ring.scale) as f32;
        stroke_circle(
            rt,
            body_cx,
            body_cy,
            r,
            palette.canopy.with_alpha(ring.alpha),
            ring.stroke_width as f32,
        )?;
    }

    // 4. Done expanding green burst ring.
    if let Some(burst) = frame.done_burst {
        let r = (burst.base_diameter * 0.5 * burst.scale) as f32;
        stroke_circle(
            rt,
            body_cx,
            body_cy,
            r,
            palette.landed.with_alpha(burst.alpha),
            burst.stroke_width as f32,
        )?;
    }

    // 5. Drop body transform: translate to origin, scale & tilt around belly (16, 16).
    let geom = create_drop_geometry(factory)?;
    let (glow_color, glow_y, stops): (Color, f32, [(f32, Color); 3]) = match frame.state {
        BuddyState::Paused | BuddyState::Waiting => (
            palette.hold.with_alpha(0.42),
            4.0,
            [
                (0.0, palette.hold.with_alpha(0.88)),
                (0.5, palette.hold),
                (1.0, palette.hold_deep),
            ],
        ),
        BuddyState::Error => (
            palette.cutaway.with_alpha(0.40),
            4.0,
            [
                (0.0, palette.cutaway.with_alpha(0.88)),
                (0.5, palette.cutaway),
                (1.0, palette.cutaway),
            ],
        ),
        BuddyState::Working => (
            palette.canopy.with_alpha(0.50),
            5.0,
            [
                (0.0, palette.canopy_hi),
                (0.5, palette.canopy),
                (1.0, palette.canopy_deep),
            ],
        ),
        _ => (
            palette.canopy.with_alpha(0.38),
            4.0,
            [
                (0.0, palette.canopy_hi),
                (0.5, palette.canopy),
                (1.0, palette.canopy_deep),
            ],
        ),
    };

    let s = frame.scale as f32;
    let local = matrix_mul(
        matrix_scale(s, s, 16.0, 16.0),
        matrix_rotate(frame.tilt_deg as f32, 16.0, 16.0),
    );
    let world = matrix_mul(local, matrix_translate(origin_x, origin_y));

    let body_grad = linear_gradient_brush(rt, (3.0, 3.0), (25.0, 25.0), &stops)?;
    let stroke_white = solid_brush(rt, Color::WHITE.with_alpha(0.95))?;

    // SAFETY: transform is saved and restored unconditionally.
    unsafe {
        let prev = get_rt_transform(rt);
        set_rt_transform(rt, matrix_mul(world, prev));

        // Soft ambient glow beneath Drop belly.
        fill_circle(
            rt,
            16.0,
            16.0 + glow_y,
            12.5,
            glow_color.with_alpha(glow_color.a * 0.45),
        )?;
        fill_circle(
            rt,
            16.0,
            16.0 + glow_y * 0.6,
            10.5,
            glow_color.with_alpha(glow_color.a * 0.65),
        )?;

        // High-contrast outer halo.
        if theme.high_contrast {
            let hc_brush = solid_brush(rt, palette.ink.with_alpha(0.60))?;
            rt.DrawGeometry(&geom, &hc_brush, 2.6, None);
        }

        // Filled Drop body.
        rt.FillGeometry(&geom, &body_grad, None);

        // Specular highlight ellipse (9x6 DIP rotated -45° at (12.5, 12.5), white @ 35%).
        let spec_brush = solid_brush(rt, Color::WHITE.with_alpha(0.35))?;
        let before_spec = get_rt_transform(rt);
        set_rt_transform(rt, matrix_mul(matrix_rotate(-45.0, 12.5, 12.5), before_spec));
        rt.FillEllipse(
            &D2D1_ELLIPSE {
                point: pt!(12.5, 12.5),
                radiusX: 4.5,
                radiusY: 3.0,
            },
            &spec_brush,
        );
        set_rt_transform(rt, before_spec);

        // Thinking diagonal shimmer band masked to DropShape.
        if let Some(phase) = frame.shimmer_phase {
            let mask_geom: windows::Win32::Graphics::Direct2D::ID2D1Geometry =
                geom.cast().map_err(d2d_err("cast ID2D1Geometry"))?;
            let layer_params = D2D1_LAYER_PARAMETERS {
                contentBounds: D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: 28.0,
                    bottom: 28.0,
                },
                geometricMask: std::mem::ManuallyDrop::new(Some(mask_geom)),
                maskAntialiasMode: windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: mat3x2!(matrix_identity()),
                opacity: 1.0,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            rt.PushLayer(&layer_params, None);
            let shimmer_x = -24.0 + 48.0 * phase;
            let shimmer_brush = linear_gradient_brush(
                rt,
                (shimmer_x, 0.0),
                (shimmer_x + 14.0, 0.0),
                &[
                    (0.0, Color::TRANSPARENT),
                    (0.45, Color::WHITE.with_alpha(0.80)),
                    (0.75, palette.sky.with_alpha(0.50)),
                    (1.0, Color::TRANSPARENT),
                ],
            )?;
            let before_shimmer = get_rt_transform(rt);
            set_rt_transform(rt, matrix_mul(matrix_rotate(25.0, 14.0, 14.0), before_shimmer));
            rt.FillRectangle(
                &D2D_RECT_F {
                    left: shimmer_x,
                    top: -10.0,
                    right: shimmer_x + 14.0,
                    bottom: 38.0,
                },
                &shimmer_brush,
            );
            set_rt_transform(rt, before_shimmer);
            rt.PopLayer();
            // Explicitly drop the ManuallyDrop geometricMask.
            let mut params_drop = layer_params;
            std::mem::ManuallyDrop::drop(&mut params_drop.geometricMask);
            std::mem::ManuallyDrop::drop(&mut params_drop.opacityBrush);
        }

        // Crisp 1.6 DIP white border.
        rt.DrawGeometry(&geom, &stroke_white, 1.6, None);

        // State inner glyphs centered on Drop belly (16, 16).
        match frame.state {
            BuddyState::Paused | BuddyState::Waiting => {
                // Two white pause bars: 2.2 x 7.0 DIP, gap 2.2 DIP.
                fill_rounded(rt, Rect::new(12.7, 12.5, 2.2, 7.0), 0.9, Color::WHITE)?;
                fill_rounded(rt, Rect::new(17.1, 12.5, 2.2, 7.0), 0.9, Color::WHITE)?;
            }
            BuddyState::Error => {
                let style = TextStyle {
                    size_dip: 11.0,
                    weight: 800,
                    ..Typography::LABEL
                };
                draw_text(
                    rt,
                    dwrite,
                    "!",
                    Rect::new(10.0, 9.5, 12.0, 13.0),
                    style,
                    Color::WHITE,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
            }
            BuddyState::Done => {
                let check_style = round_stroke_style(factory, false)?;
                let white_brush = solid_brush(rt, Color::WHITE)?;
                rt.DrawLine(pt!(12.6, 16.2), pt!(15.0, 18.6), &white_brush, 2.0, &check_style);
                rt.DrawLine(pt!(15.0, 18.6), pt!(19.6, 13.4), &white_brush, 2.0, &check_style);
            }
            _ => {}
        }

        set_rt_transform(rt, prev);
    }

    Ok(())
}

// ------------------------------------------------------------------ LabelPill, ConfirmPill, SpeechBubble

/// Extra vertical breathing room (DIPs) between Drop bottom and LabelPill / ConfirmPill top.
const DROP_PILL_EXTRA_GAP: f32 = 8.0;

fn shift_rect_y(r: Rect, dy: f32) -> Rect {
    Rect::new(r.x, r.y + dy, r.w, r.h)
}

/// Renders the `26 DIP` frosted `LabelPill` beneath the Drop.
pub fn draw_label_pill(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    layout: &LabelPillLayout,
    frame: &BuddyFrame,
    palette: &Palette,
) -> Result<(), String> {
    let Some(text) = frame.label_text.as_deref() else {
        return Ok(());
    };
    let pill = shift_rect_y(layout.pill, DROP_PILL_EXTRA_GAP);
    let dot = shift_rect_y(layout.dot, DROP_PILL_EXTRA_GAP);
    let label = shift_rect_y(layout.label, DROP_PILL_EXTRA_GAP);
    let stop_btn = shift_rect_y(layout.stop_btn, DROP_PILL_EXTRA_GAP);

    let radius = pill.h * 0.5;
    // Two-layer subtle drop shadow.
    fill_rounded(
        rt,
        Rect::new(pill.x, pill.y + 4.0, pill.w, pill.h),
        radius,
        Color::BLACK.with_alpha(0.14),
    )?;
    fill_rounded(rt, pill, radius, palette.material_tint)?;
    stroke_rounded(rt, pill, radius, palette.hairline, 0.8)?;

    let dot_color = match frame.state {
        BuddyState::Paused | BuddyState::Waiting => palette.hold,
        BuddyState::Error => palette.cutaway,
        BuddyState::Done => palette.landed,
        BuddyState::Thinking => palette.sky,
        _ => palette.canopy,
    }
    .with_alpha(frame.pill_dot_alpha);
    fill_circle(rt, dot.x + dot.w * 0.5, dot.y + dot.h * 0.5, dot.w * 0.5, dot_color)?;

    draw_text(
        rt,
        dwrite,
        text,
        label,
        Typography::LABEL,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // 18x18 Stop button: ink@10% circle + 7x7 rounded-1.5 square.
    fill_circle(
        rt,
        stop_btn.x + stop_btn.w * 0.5,
        stop_btn.y + stop_btn.h * 0.5,
        stop_btn.w * 0.5,
        palette.ink.with_alpha(0.10),
    )?;
    let sq = Rect::new(
        stop_btn.x + (stop_btn.w - 7.0) * 0.5,
        stop_btn.y + (stop_btn.h - 7.0) * 0.5,
        7.0,
        7.0,
    );
    fill_rounded(rt, sq, 1.5, palette.ink.with_alpha(0.85))?;
    Ok(())
}

/// Renders the `34 DIP` `ConfirmPill` with countdown arc, tabular seconds, summary,
/// hairline divider, Cancel pill, and Now button.
pub fn draw_confirm_pill(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    layout: &ConfirmPillLayout,
    confirm: &ConfirmFrame,
    palette: &Palette,
) -> Result<(), String> {
    let pill = shift_rect_y(layout.pill, DROP_PILL_EXTRA_GAP);
    let countdown_ring = shift_rect_y(layout.countdown_ring, DROP_PILL_EXTRA_GAP);
    let summary = shift_rect_y(layout.summary, DROP_PILL_EXTRA_GAP);
    let divider = shift_rect_y(layout.divider, DROP_PILL_EXTRA_GAP);
    let cancel_btn = shift_rect_y(layout.cancel_btn, DROP_PILL_EXTRA_GAP);
    let now_btn = shift_rect_y(layout.now_btn, DROP_PILL_EXTRA_GAP);

    let radius = pill.h * 0.5;
    fill_rounded(
        rt,
        Rect::new(pill.x, pill.y + 5.0, pill.w, pill.h),
        radius,
        Color::BLACK.with_alpha(0.18),
    )?;
    fill_rounded(rt, pill, radius, palette.material_tint)?;
    stroke_rounded(rt, pill, radius, palette.hairline_strong, 1.0)?;

    // Countdown ring background + active hold arc from -90 deg.
    let cx = countdown_ring.x + countdown_ring.w * 0.5;
    let cy = countdown_ring.y + countdown_ring.h * 0.5;
    let r = (countdown_ring.w * 0.5) - 1.5;
    stroke_circle(rt, cx, cy, r, palette.hairline_strong, 2.2)?;
    draw_arc_stroke(rt, factory, cx, cy, r, confirm.fraction, palette.hold, 2.2)?;

    let secs_str = format!("{}", confirm.remaining_secs.ceil() as u32);
    draw_text(
        rt,
        dwrite,
        &secs_str,
        countdown_ring,
        Typography::MONO_STRONG,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    draw_text(
        rt,
        dwrite,
        &confirm.summary,
        summary,
        Typography::LABEL,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    fill_rounded(rt, divider, 0.5, palette.hairline_strong)?;

    // Cancel pill button (ink@7%).
    fill_rounded(rt, cancel_btn, cancel_btn.h * 0.5, palette.ink.with_alpha(0.08))?;
    draw_text(
        rt,
        dwrite,
        "Cancel",
        cancel_btn,
        Typography::LABEL,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Now button (canopy text; dimmed during 0.5s settle window).
    let now_color = if confirm.settled { palette.canopy } else { palette.ink3 };
    draw_text(
        rt,
        dwrite,
        "Now",
        now_btn,
        Typography::LABEL,
        now_color,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_arc_stroke(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    cx: f32,
    cy: f32,
    r: f32,
    fraction: f32,
    color: Color,
    stroke_w: f32,
) -> Result<(), String> {
    let frac = fraction.clamp(0.0, 1.0);
    if frac <= 0.005 {
        return Ok(());
    }
    if frac >= 0.995 {
        return stroke_circle(rt, cx, cy, r, color, stroke_w);
    }
    let start_angle = -PI * 0.5;
    let end_angle = start_angle + 2.0 * PI * frac;
    let sx = cx + r * start_angle.cos();
    let sy = cy + r * start_angle.sin();
    let ex = cx + r * end_angle.cos();
    let ey = cy + r * end_angle.sin();
    let style = round_stroke_style(factory, false)?;
    let brush = solid_brush(rt, color)?;
    // SAFETY: valid D2D path geometry construction.
    unsafe {
        let geom = factory.CreatePathGeometry().map_err(d2d_err("arc PathGeometry"))?;
        let sink = geom.Open().map_err(d2d_err("arc Open"))?;
        sink.BeginFigure(pt!(sx, sy), D2D1_FIGURE_BEGIN_HOLLOW);
        sink.AddArc(&D2D1_ARC_SEGMENT {
            point: pt!(ex, ey),
            size: D2D_SIZE_F { width: r, height: r },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: if frac > 0.5 {
                D2D1_ARC_SIZE_LARGE
            } else {
                D2D1_ARC_SIZE_SMALL
            },
        });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close().map_err(d2d_err("arc Close"))?;
        rt.DrawGeometry(&geom, &brush, stroke_w, &style);
    }
    Ok(())
}

/// Renders `SpeechBubble` beside the Drop (`maxWidth: 240 DIP`, flips left near right edge).
pub fn draw_speech_bubble(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    drop_center: Point2D,
    bubble: &SpeechBubbleFrame,
    palette: &Palette,
) -> Result<(), String> {
    if bubble.opacity <= 0.01 || bubble.visible_text.is_empty() {
        return Ok(());
    }
    let w = (bubble.visible_text.chars().count() as f32 * 7.2 + 24.0).clamp(72.0, 240.0);
    let lines = (bubble.visible_text.chars().count() / 30 + 1).clamp(1, 4) as f32;
    let h = lines * 18.0 + 16.0;
    let x = if bubble.flip_left {
        (drop_center.x as f32 - 18.0 - w).max(8.0)
    } else {
        drop_center.x as f32 + 20.0
    };
    let y = (drop_center.y as f32 - h * 0.5).max(8.0);
    let rect = Rect::new(x, y, w, h);

    fill_rounded(
        rt,
        Rect::new(rect.x, rect.y + 4.0, rect.w, rect.h),
        RADIUS_BUBBLE,
        Color::BLACK.with_alpha(0.14 * bubble.opacity),
    )?;
    fill_rounded(
        rt,
        rect,
        RADIUS_BUBBLE,
        palette
            .material_tint
            .with_alpha(palette.material_tint.a * bubble.opacity),
    )?;
    stroke_rounded(
        rt,
        rect,
        RADIUS_BUBBLE,
        palette.hairline.with_alpha(palette.hairline.a * bubble.opacity),
        0.8,
    )?;

    let text_color = match bubble.kind {
        SpeechBubbleKind::Say => palette.ink.with_alpha(bubble.opacity),
        SpeechBubbleKind::Transcript => palette.ink2.with_alpha(bubble.opacity),
    };
    let text_rect = rect.inset(12.0, 8.0);
    draw_text(
        rt,
        dwrite,
        &bubble.visible_text,
        text_rect,
        Typography::BUBBLE,
        text_color,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        true,
    )?;

    if bubble.caret_visible {
        let caret_x = (text_rect.right() - 4.0).max(text_rect.x + 6.0);
        fill_rounded(
            rt,
            Rect::new(caret_x, text_rect.y + 2.0, 1.5, 15.0),
            0.75,
            palette.canopy,
        )?;
    }
    Ok(())
}

// ------------------------------------------------------------------ Skydive Command Bar

#[derive(Debug, Clone)]
pub struct CommandBarVisualState {
    pub input_text: String,
    pub mode: Mode,
    pub listening: bool,
    pub active: bool,
    pub audio_level: f32,
    pub time_secs: f32,
}

impl Default for CommandBarVisualState {
    fn default() -> Self {
        Self {
            input_text: String::new(),
            mode: Mode::Guide,
            listening: false,
            active: false,
            audio_level: 0.0,
            time_secs: 0.0,
        }
    }
}

/// Draws the 4-bar animated voice waveform centered at `(cx, cy)`.
fn draw_mic_waveform(
    rt: &ID2D1RenderTarget,
    cx: f32,
    cy: f32,
    audio_level: f32,
    time_secs: f32,
    color: Color,
) -> Result<(), String> {
    let lv = audio_level.clamp(0.15, 1.0);
    for i in 0..4 {
        let phase = time_secs * 6.0 + (i as f32) * 1.1;
        let bar_h = (5.0 + 10.0 * lv * (0.5 + 0.5 * phase.sin())).clamp(4.0, 16.0);
        let bx = cx - 7.5 + (i as f32) * 4.5;
        let by = cy - bar_h * 0.5;
        fill_rounded(rt, Rect::new(bx, by, 2.5, bar_h), 1.25, color)?;
    }
    Ok(())
}

/// Draws the full microphone icon (capsule + U-arc cradle + stem + base) centered at `(cx, cy)`.
fn draw_mic_icon(rt: &ID2D1RenderTarget, cx: f32, cy: f32, color: Color) -> Result<(), String> {
    // Mic capsule.
    fill_rounded(rt, Rect::new(cx - 2.6, cy - 7.0, 5.2, 8.6), 2.6, color)?;

    // U-arc cradle around the lower half of the capsule.
    // SAFETY: rt is a valid Direct2D render target; factory and geometry stay scoped.
    unsafe {
        if let Ok(factory) = rt.GetFactory()
            && let Ok(geom) = factory.CreatePathGeometry()
            && let Ok(sink) = geom.Open()
        {
            let arc_r = 5.0f32;
            let arc_y = cy - 1.2;
            sink.BeginFigure(pt!(cx - arc_r, arc_y), D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: pt!(cx + arc_r, arc_y),
                size: D2D_SIZE_F {
                    width: arc_r,
                    height: arc_r,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                arcSize: D2D1_ARC_SIZE_SMALL,
            });
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            if sink.Close().is_ok() {
                let brush = solid_brush(rt, color)?;
                rt.DrawGeometry(&geom, &brush, 1.5, None);
            }
        }
    }

    // Stem and base.
    fill_rounded(rt, Rect::new(cx - 0.75, cy + 3.6, 1.5, 3.2), 0.75, color)?;
    fill_rounded(rt, Rect::new(cx - 3.2, cy + 6.4, 6.4, 1.5), 0.75, color)?;
    Ok(())
}

/// Renders the Skydive-style top-center `420 x 46` DIP floating command capsule.
pub fn draw_command_bar(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    layout: &CommandBarLayout,
    state: &CommandBarVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let bounds = Rect::new(0.0, 0.0, layout.window.w, layout.window.h);
    let pill = bounds.inset(0.5, 0.5);
    let radius = pill.h * 0.5;
    let pill_fill = palette.material_tint.with_alpha(palette.material_tint.a.max(0.94));

    fill_rounded(rt, pill, radius, pill_fill)?;
    let border_col = if state.listening {
        palette.canopy.with_alpha(0.65)
    } else {
        palette.hairline_strong
    };
    stroke_rounded(rt, pill, radius, border_col, 1.0)?;

    // Mic / animated 4-bar waveform circle (28 DIP).
    let mic_cx = layout.mic_btn.x + layout.mic_btn.w * 0.5;
    let mic_cy = layout.mic_btn.y + layout.mic_btn.h * 0.5;
    let mic_bg = if state.listening {
        palette.canopy
    } else {
        palette.surface_sunken
    };
    fill_circle(rt, mic_cx, mic_cy, layout.mic_btn.w * 0.5, mic_bg)?;

    if state.listening {
        draw_mic_waveform(rt, mic_cx, mic_cy, state.audio_level, state.time_secs, Color::WHITE)?;
    } else {
        draw_mic_icon(rt, mic_cx, mic_cy, palette.ink)?;
    }

    // Subtle `Ctrl+Space` keycap hint pill on the idle Command Bar (right of placeholder, before Guide pill).
    let show_idle_keycap = !state.active && !state.listening && state.input_text.is_empty();
    let input_rect = if show_idle_keycap {
        let keycap_w = 68.0;
        let keycap_h = 20.0;
        let keycap = Rect::new(
            layout.mode_badge.x - 6.0 - keycap_w,
            (bounds.h - keycap_h) * 0.5,
            keycap_w,
            keycap_h,
        );
        fill_rounded(rt, keycap, 5.0, palette.surface_sunken)?;
        stroke_rounded(rt, keycap, 5.0, palette.hairline, 0.8)?;
        let keycap_style = TextStyle {
            size_dip: 10.0,
            ..Typography::MONO
        };
        draw_text(
            rt,
            dwrite,
            "Ctrl+Space",
            keycap,
            keycap_style,
            palette.ink3,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        Rect::new(
            layout.input.x,
            layout.input.y,
            (keycap.x - 6.0 - layout.input.x).max(40.0),
            layout.input.h,
        )
    } else {
        layout.input
    };

    // Input text or placeholder.
    let (display_text, text_color) = if state.input_text.is_empty() {
        (
            if state.listening {
                "Listening… speak or type"
            } else {
                "Ask Freefall to do something"
            },
            palette.ink3,
        )
    } else {
        (state.input_text.as_str(), palette.ink)
    };
    draw_text(
        rt,
        dwrite,
        display_text,
        input_rect,
        Typography::BODY,
        text_color,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Compact mode pill badge.
    fill_rounded(rt, layout.mode_badge, layout.mode_badge.h * 0.5, palette.canopy_soft)?;
    stroke_rounded(
        rt,
        layout.mode_badge,
        layout.mode_badge.h * 0.5,
        palette.canopy.with_alpha(0.35),
        0.8,
    )?;
    draw_text(
        rt,
        dwrite,
        mode_display_name(state.mode),
        layout.mode_badge,
        Typography::CAPTION,
        palette.accent_text,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Active Stop button.
    if let Some(stop) = layout.stop_btn {
        fill_circle(
            rt,
            stop.x + stop.w * 0.5,
            stop.y + stop.h * 0.5,
            stop.w * 0.5,
            palette.cutaway.with_alpha(0.16),
        )?;
        let sq = Rect::new(stop.x + (stop.w - 8.0) * 0.5, stop.y + (stop.h - 8.0) * 0.5, 8.0, 8.0);
        fill_rounded(rt, sq, 1.5, palette.cutaway)?;
    }

    // Expand chevron button.
    fill_circle(
        rt,
        layout.expand_btn.x + layout.expand_btn.w * 0.5,
        layout.expand_btn.y + layout.expand_btn.h * 0.5,
        layout.expand_btn.w * 0.5,
        palette.ink.with_alpha(0.06),
    )?;
    draw_text(
        rt,
        dwrite,
        "▾",
        layout.expand_btn,
        Typography::LABEL,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    Ok(())
}

// ------------------------------------------------------------------ System Tray Popover

#[derive(Debug, Clone, PartialEq)]
pub struct PopoverVisualState {
    pub status_label: String,
    pub privacy_banner: Option<String>,
    pub ask_text: String,
    pub hotkey_ptt: String,
    pub listening: bool,
    pub audio_level: f32,
    pub time_secs: f32,
    pub listening_secs: f32,
    pub live_on: bool,
    pub mode: Mode,
    pub drive_consent: bool,
    pub answer_text: Option<String>,
    pub active_task: Option<TaskRecord>,
    pub recent_tasks: Vec<TaskRecord>,
}

/// Renders the `360` DIP System Tray Popover with header, privacy banner, Ask field,
/// Live toggle, 4-way Mode segments, Answer card, Now task timeline, Recent tasks, and footer.
pub fn draw_popover(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    layout: &PopoverLayout,
    state: &PopoverVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let bounds = Rect::new(0.0, 0.0, layout.window.w, layout.window.h);
    let card = bounds.inset(0.5, 0.5);
    fill_rounded(rt, card, RADIUS_POPOVER, palette.surface)?;
    stroke_rounded(rt, card, RADIUS_POPOVER, palette.hairline_strong, 1.0)?;

    // 1. Header: Drop mark + "Freefall" + status pill + gear button.
    draw_drop_mark(
        rt,
        factory,
        Rect::new(layout.header.x, layout.header.y + 5.0, 18.0, 18.0),
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "Freefall",
        Rect::new(layout.header.x + 24.0, layout.header.y, 96.0, layout.header.h),
        Typography::TITLE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    let status_pill = Rect::new(layout.settings_btn.x - 102.0, layout.header.y + 3.0, 94.0, 22.0);
    let status_lower = state.status_label.to_ascii_lowercase();
    let status_color =
        if state.listening || status_lower.starts_with("listening") || status_lower.starts_with("working") {
            palette.canopy
        } else if status_lower.starts_with("ready") {
            palette.landed
        } else if status_lower.contains("error") || status_lower.contains("not reachable") {
            palette.cutaway
        } else {
            palette.sky
        };
    fill_rounded(rt, status_pill, 11.0, status_color.with_alpha(0.14))?;
    fill_circle(rt, status_pill.x + 10.0, status_pill.y + 11.0, 3.0, status_color)?;
    draw_text(
        rt,
        dwrite,
        &state.status_label,
        Rect::new(status_pill.x + 17.0, status_pill.y, status_pill.w - 20.0, status_pill.h),
        Typography::CAPTION,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    fill_circle(
        rt,
        layout.settings_btn.x + 14.0,
        layout.settings_btn.y + 14.0,
        13.0,
        palette.ink.with_alpha(0.06),
    )?;
    draw_text(
        rt,
        dwrite,
        "⚙",
        layout.settings_btn,
        Typography::HEADLINE,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // 2. Conditional Privacy / Sending banner.
    if layout.banners.h > 0.0
        && let Some(banner) = state.privacy_banner.as_deref()
    {
        fill_rounded(rt, layout.banners, 8.0, palette.canopy_soft)?;
        fill_circle(
            rt,
            layout.banners.x + 12.0,
            layout.banners.y + layout.banners.h * 0.5,
            3.0,
            palette.canopy,
        )?;
        draw_text(
            rt,
            dwrite,
            banner,
            Rect::new(
                layout.banners.x + 22.0,
                layout.banners.y,
                layout.banners.w - 28.0,
                layout.banners.h,
            ),
            Typography::CAPTION,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // 3. Ask field (`40 DIP`, `8 DIP` radius, `surface_sunken`, `canopy@60%` focus ring).
    fill_rounded(rt, layout.ask_field, RADIUS_INPUT, palette.surface_sunken)?;
    let field_border = if state.listening {
        palette.canopy.with_alpha(0.90)
    } else {
        palette.canopy.with_alpha(0.45)
    };
    stroke_rounded(
        rt,
        layout.ask_field,
        RADIUS_INPUT,
        field_border,
        if state.listening { 1.6 } else { 1.1 },
    )?;
    let ask_mic_cx = layout.ask_mic_btn.x + layout.ask_mic_btn.w * 0.5;
    let ask_mic_cy = layout.ask_mic_btn.y + layout.ask_mic_btn.h * 0.5;
    let ask_mic_r = layout.ask_mic_btn.w * 0.5;
    if state.listening {
        // Active mic capture: solid orange circle + live animated 4-bar waveform.
        fill_circle(rt, ask_mic_cx, ask_mic_cy, ask_mic_r, palette.canopy)?;
        draw_mic_waveform(
            rt,
            ask_mic_cx,
            ask_mic_cy,
            state.audio_level.max(0.18),
            state.time_secs,
            Color::WHITE,
        )?;
    } else {
        // Idle mic button: transparent with crisp orange ring + orange mic icon (macOS PopoverView parity).
        stroke_circle(rt, ask_mic_cx, ask_mic_cy, ask_mic_r - 0.6, palette.canopy, 1.3)?;
        draw_mic_icon(rt, ask_mic_cx, ask_mic_cy, palette.canopy)?;
    }
    let keycap = Rect::new(layout.ask_field.right() - 78.0, layout.ask_field.y + 9.0, 70.0, 22.0);
    fill_rounded(rt, keycap, 5.0, palette.surface)?;
    stroke_rounded(rt, keycap, 5.0, palette.hairline_strong, 0.8)?;
    draw_text(
        rt,
        dwrite,
        if state.listening {
            "Click Mic"
        } else {
            &state.hotkey_ptt
        },
        keycap,
        Typography::MONO,
        if state.listening { palette.canopy } else { palette.ink2 },
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let listening_placeholder = if state.listening_secs >= 0.1 {
        format!("Listening ({:.1}s)…", state.listening_secs)
    } else {
        "Listening… speak now".to_string()
    };
    let (ask_txt, ask_col) = if !state.ask_text.is_empty() {
        (state.ask_text.as_str(), palette.ink)
    } else if state.listening {
        (listening_placeholder.as_str(), palette.canopy)
    } else {
        ("Ask Freefall…", palette.ink3)
    };
    draw_text(
        rt,
        dwrite,
        ask_txt,
        Rect::new(
            layout.ask_mic_btn.right() + 8.0,
            layout.ask_field.y,
            keycap.x - layout.ask_mic_btn.right() - 12.0,
            layout.ask_field.h,
        ),
        Typography::BODY,
        ask_col,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Live audio level bar along the bottom edge of Ask field while capturing.
    if state.listening {
        let lvl = state.audio_level.clamp(0.0, 1.0);
        let meter_x = layout.ask_mic_btn.right() + 8.0;
        let meter_w = (keycap.x - meter_x - 8.0).max(24.0);
        let meter_y = layout.ask_field.bottom() - 4.5;
        fill_rounded(
            rt,
            Rect::new(meter_x, meter_y, meter_w, 2.5),
            1.25,
            palette.ink.with_alpha(0.08),
        )?;
        let fill_w = (meter_w * lvl).max(if lvl > 0.01 { 4.0 } else { 0.0 });
        if fill_w > 0.5 {
            let meter_col = if lvl >= 0.04 { palette.landed } else { palette.canopy };
            fill_rounded(rt, Rect::new(meter_x, meter_y, fill_w, 2.5), 1.25, meter_col)?;
        }
    }

    // Talk hint row.
    draw_text(
        rt,
        dwrite,
        &format!("Hold {} to talk from any app", state.hotkey_ptt),
        Rect::new(
            layout.ask_field.x,
            layout.ask_field.bottom() + 4.0,
            layout.ask_field.w,
            16.0,
        ),
        Typography::CAPTION,
        palette.ink3,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // 4. Live toggle row.
    let live_y = layout.live_switch.y;
    fill_circle(
        rt,
        layout.ask_field.x + 5.0,
        live_y + 11.0,
        3.0,
        if state.live_on { palette.canopy } else { palette.ink3 },
    )?;
    draw_text(
        rt,
        dwrite,
        "Live",
        Rect::new(layout.ask_field.x + 14.0, live_y, 44.0, 22.0),
        Typography::HEADLINE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "Talk while it watches and acts",
        Rect::new(
            layout.ask_field.x + 52.0,
            live_y,
            layout.live_switch.x - layout.ask_field.x - 58.0,
            22.0,
        ),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_toggle_switch(rt, layout.live_switch, state.live_on, palette)?;

    // 5. 4-way Mode segments (`Dry-run` | `Background` | `Drive` | `Guide`).
    let seg_track = Rect::new(
        layout.mode_segments[0].x,
        layout.mode_segments[0].y,
        layout.mode_segments[3].right() - layout.mode_segments[0].x,
        layout.mode_segments[0].h,
    );
    fill_rounded(rt, seg_track, 7.0, palette.surface_sunken)?;
    let modes = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];
    for (i, &m) in modes.iter().enumerate() {
        let r = layout.mode_segments[i];
        let selected = state.mode == m;
        let disabled = m == Mode::Drive && !state.drive_consent;
        if selected {
            fill_rounded(rt, r.inset(2.0, 2.0), 5.0, palette.surface)?;
            stroke_rounded(rt, r.inset(2.0, 2.0), 5.0, palette.hairline_strong, 0.8)?;
        }
        let col = if disabled {
            palette.ink3
        } else if selected {
            palette.ink
        } else {
            palette.ink2
        };
        draw_text(
            rt,
            dwrite,
            mode_display_name(m),
            r,
            Typography::CAPTION,
            col,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }
    draw_text(
        rt,
        dwrite,
        mode_description(state.mode),
        Rect::new(seg_track.x, seg_track.bottom() + 4.0, seg_track.w, 16.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // 6. Optional Answer card.
    if let (Some(card), Some(ans)) = (layout.answer_card, state.answer_text.as_deref()) {
        fill_rounded(rt, card, 10.0, palette.surface_sunken)?;
        stroke_rounded(rt, card, 10.0, palette.hairline, 0.8)?;
        draw_text(
            rt,
            dwrite,
            "Answer",
            Rect::new(card.x + 10.0, card.y + 6.0, 80.0, 16.0),
            Typography::CAPTION,
            palette.accent_text,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;

        // Top-right Dismiss (`×`) button.
        let dismiss_btn = Rect::new(card.right() - 24.0, card.y + 5.0, 18.0, 18.0);
        fill_circle(
            rt,
            dismiss_btn.x + dismiss_btn.w * 0.5,
            dismiss_btn.y + dismiss_btn.h * 0.5,
            dismiss_btn.w * 0.5,
            palette.ink.with_alpha(0.07),
        )?;
        draw_text(
            rt,
            dwrite,
            "×",
            dismiss_btn,
            Typography::LABEL,
            palette.ink2,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;

        draw_text(
            rt,
            dwrite,
            ans,
            Rect::new(card.x + 10.0, card.y + 24.0, card.w - 20.0, (card.h - 56.0).max(16.0)),
            Typography::CALLOUT,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            true,
        )?;

        // Bottom-left `Copy` + `Insert` rounded pill buttons.
        let btn_h = 20.0;
        let btn_y = card.bottom() - 28.0;
        let copy_btn = Rect::new(card.x + 10.0, btn_y, 50.0, btn_h);
        fill_rounded(rt, copy_btn, btn_h * 0.5, palette.surface)?;
        stroke_rounded(rt, copy_btn, btn_h * 0.5, palette.hairline_strong, 0.8)?;
        draw_text(
            rt,
            dwrite,
            "Copy",
            copy_btn,
            Typography::CAPTION,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;

        let insert_btn = Rect::new(copy_btn.right() + 6.0, btn_y, 54.0, btn_h);
        fill_rounded(rt, insert_btn, btn_h * 0.5, palette.canopy_soft)?;
        stroke_rounded(rt, insert_btn, btn_h * 0.5, palette.canopy.with_alpha(0.35), 0.8)?;
        draw_text(
            rt,
            dwrite,
            "Insert",
            insert_btn,
            Typography::CAPTION,
            palette.accent_text,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // 7. Optional Now task card with timeline rail & step glyphs.
    if let (Some(card), Some(task)) = (layout.now_card, state.active_task.as_ref()) {
        fill_rounded(rt, card, 10.0, palette.surface_sunken)?;
        stroke_rounded(rt, card, 10.0, palette.hairline, 0.8)?;
        draw_text(
            rt,
            dwrite,
            &task.title,
            Rect::new(card.x + 10.0, card.y + 7.0, card.w - 76.0, 20.0),
            Typography::HEADLINE,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        if let Some(stop) = layout.now_stop_btn {
            fill_rounded(rt, stop, stop.h * 0.5, palette.cutaway.with_alpha(0.14))?;
            draw_text(
                rt,
                dwrite,
                "Stop",
                stop,
                Typography::CAPTION,
                palette.cutaway,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
        }
        draw_task_timeline(rt, dwrite, card, &task.steps, palette)?;
    }

    // 8. Recent tasks.
    for (row, task) in layout.recent_rows.iter().zip(state.recent_tasks.iter()) {
        fill_rounded(rt, *row, 6.0, palette.surface_sunken.with_alpha(0.7))?;
        fill_circle(rt, row.x + 12.0, row.y + row.h * 0.5, 4.0, palette.landed)?;
        draw_text(
            rt,
            dwrite,
            &task.title,
            Rect::new(row.x + 24.0, row.y, row.w - 78.0, row.h),
            Typography::CALLOUT,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            &format!("{:.1}s", task.duration_s),
            Rect::new(row.right() - 50.0, row.y, 42.0, row.h),
            Typography::MONO,
            palette.ink3,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // 9. Footer (`History`, `Settings`, `Quit`).
    draw_text(
        rt,
        dwrite,
        "History",
        layout.footer_history,
        Typography::LABEL,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "Settings",
        layout.footer_settings,
        Typography::LABEL,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "Quit",
        layout.footer_quit,
        Typography::LABEL,
        palette.ink3,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    Ok(())
}

fn draw_task_timeline(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    card: Rect,
    steps: &[StepRecord],
    palette: &Palette,
) -> Result<(), String> {
    let shown = steps.len().min(3);
    if shown == 0 {
        return Ok(());
    }
    let rail_x = card.x + 15.0;
    let first_y = card.y + 38.0;
    let row_h = 16.0;
    if shown > 1 {
        let rail = Rect::new(rail_x - 0.5, first_y, 1.0, row_h * (shown - 1) as f32);
        fill_rounded(rt, rail, 0.5, palette.hairline_strong)?;
    }
    for (i, step) in steps.iter().take(shown).enumerate() {
        let cy = first_y + i as f32 * row_h;
        match step.status {
            StepStatus::Done => fill_circle(rt, rail_x, cy, 4.0, palette.landed)?,
            StepStatus::Active => fill_circle(rt, rail_x, cy, 4.0, palette.canopy)?,
            StepStatus::Waiting => stroke_circle(rt, rail_x, cy, 4.0, palette.hold, 1.6)?,
            StepStatus::Failed => fill_circle(rt, rail_x, cy, 4.0, palette.cutaway)?,
            StepStatus::Todo => stroke_circle(rt, rail_x, cy, 3.5, palette.ink3, 1.2)?,
        }
        draw_text(
            rt,
            dwrite,
            &step.label,
            Rect::new(card.x + 26.0, cy - 8.0, card.w - 80.0, 16.0),
            Typography::CAPTION,
            palette.ink2,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            &format!("{}ms", step.duration_ms),
            Rect::new(card.right() - 52.0, cy - 8.0, 44.0, 16.0),
            Typography::MONO,
            palette.ink3,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }
    Ok(())
}

fn draw_toggle_switch(rt: &ID2D1RenderTarget, rect: Rect, on: bool, palette: &Palette) -> Result<(), String> {
    let r = rect.h * 0.5;
    let bg = if on { palette.canopy } else { palette.hairline_strong };
    fill_rounded(rt, rect, r, bg)?;
    let knob_r = r - 3.0;
    let knob_x = if on { rect.right() - r } else { rect.x + r };
    fill_circle(rt, knob_x, rect.y + r, knob_r, Color::WHITE)?;
    Ok(())
}

// ------------------------------------------------------------------ Guide / Draw Primitives

/// Renders all active `DrawItem`s on the `DrawPanel` with triple-pass glow + dark halo + crisp stroke,
/// numbered step badges, labeled pills with `"F"` mark, frosted cards/answers, and hover `18x18` close `X`.
pub fn draw_draw_primitives(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    items: &[DrawItem],
    hovered_id: Option<&str>,
    t: f64,
    palette: &Palette,
) -> Result<(), String> {
    let round_style = round_stroke_style(factory, false)?;
    for item in items {
        let opacity = item.opacity_at(t);
        if opacity <= 0.01 {
            continue;
        }
        let col = item.color.with_alpha(item.color.a * opacity);
        let w = item.stroke_width as f32;
        let glow_col = col.with_alpha(0.35 * opacity);
        let halo_col = Color::BLACK.with_alpha(0.28 * opacity);

        match item.shape {
            DrawShape::Box | DrawShape::Highlight => {
                let fill_alpha = if item.shape == DrawShape::Highlight { 0.14 } else { 0.08 };
                fill_rounded(rt, item.bounds, 6.0, col.with_alpha(fill_alpha * opacity))?;
                stroke_rounded(rt, item.bounds, 6.0, glow_col, w + 6.0)?;
                stroke_rounded(rt, item.bounds, 6.0, halo_col, w + 2.5)?;
                stroke_rounded(rt, item.bounds, 6.0, col, w)?;
            }
            DrawShape::Circle | DrawShape::Ellipse => {
                let cx = item.bounds.x + item.bounds.w * 0.5;
                let cy = item.bounds.y + item.bounds.h * 0.5;
                let rx = item.bounds.w * 0.5;
                let ry = item.bounds.h * 0.5;
                let ell = D2D1_ELLIPSE {
                    point: pt!(cx, cy),
                    radiusX: rx,
                    radiusY: ry,
                };
                // SAFETY: valid render target and brushes.
                unsafe {
                    rt.DrawEllipse(&ell, &solid_brush(rt, glow_col)?, w + 6.0, &round_style);
                    rt.DrawEllipse(&ell, &solid_brush(rt, halo_col)?, w + 2.5, &round_style);
                    rt.DrawEllipse(&ell, &solid_brush(rt, col)?, w, &round_style);
                }
            }
            DrawShape::Line | DrawShape::Arrow | DrawShape::Stroke | DrawShape::Pen | DrawShape::Marker => {
                if item.points.len() >= 2 {
                    let is_marker = item.shape == DrawShape::Marker;
                    let stroke_col = if is_marker { col.with_alpha(0.38 * opacity) } else { col };
                    // SAFETY: valid render target and brushes.
                    unsafe {
                        let b_glow = solid_brush(rt, glow_col)?;
                        let b_halo = solid_brush(rt, halo_col)?;
                        let b_main = solid_brush(rt, stroke_col)?;
                        for seg in item.points.windows(2) {
                            let p0 = pt!(seg[0].x as f32, seg[0].y as f32);
                            let p1 = pt!(seg[1].x as f32, seg[1].y as f32);
                            if !is_marker {
                                rt.DrawLine(p0, p1, &b_glow, w + 6.0, &round_style);
                                rt.DrawLine(p0, p1, &b_halo, w + 2.5, &round_style);
                            }
                            rt.DrawLine(p0, p1, &b_main, w, &round_style);
                        }
                        if item.shape == DrawShape::Arrow {
                            let p0 = item.points[item.points.len() - 2];
                            let p1 = item.points[item.points.len() - 1];
                            draw_arrowhead(rt, p0, p1, &b_main, w, &round_style);
                        }
                    }
                }
            }
            DrawShape::Step => {
                let cx = item.bounds.x + item.bounds.w * 0.5;
                let cy = item.bounds.y + item.bounds.h * 0.5;
                fill_circle(rt, cx, cy, 13.0, col)?;
                stroke_circle(rt, cx, cy, 13.0, Color::WHITE.with_alpha(opacity), 2.0)?;
                let num = item.spec.step.map_or_else(|| "1".to_string(), |n| n.to_string());
                draw_text(
                    rt,
                    dwrite,
                    &num,
                    item.bounds,
                    Typography::HEADLINE,
                    Color::WHITE.with_alpha(opacity),
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
            }
            DrawShape::Label => {
                let r = item.bounds.h * 0.5;
                fill_rounded(rt, item.bounds, r, col)?;
                stroke_rounded(rt, item.bounds, r, Color::WHITE.with_alpha(0.45 * opacity), 1.0)?;
                // Freefall "F" badge mark on left of label pill.
                let mark = Rect::new(item.bounds.x + 5.0, item.bounds.y + 4.0, 18.0, 18.0);
                fill_circle(
                    rt,
                    mark.x + 9.0,
                    mark.y + 9.0,
                    8.5,
                    Color::WHITE.with_alpha(0.22 * opacity),
                )?;
                draw_text(
                    rt,
                    dwrite,
                    "F",
                    mark,
                    Typography::CAPTION,
                    Color::WHITE.with_alpha(opacity),
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                let text = item.sanitized_text.as_deref().unwrap_or("Step");
                draw_text(
                    rt,
                    dwrite,
                    text,
                    Rect::new(item.bounds.x + 26.0, item.bounds.y, item.bounds.w - 32.0, item.bounds.h),
                    Typography::LABEL,
                    Color::WHITE.with_alpha(opacity),
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
            }
            DrawShape::Text => {
                let text = item.sanitized_text.as_deref().unwrap_or("");
                let shadow_rect = Rect::new(item.bounds.x + 1.5, item.bounds.y + 1.5, item.bounds.w, item.bounds.h);
                draw_text(
                    rt,
                    dwrite,
                    text,
                    shadow_rect,
                    Typography::TITLE,
                    Color::BLACK.with_alpha(0.55 * opacity),
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                draw_text(
                    rt,
                    dwrite,
                    text,
                    item.bounds,
                    Typography::TITLE,
                    col,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
            }
            DrawShape::Card | DrawShape::Answer => {
                let card = item.card_rect.unwrap_or(item.bounds);
                let radius = if item.shape == DrawShape::Answer {
                    RADIUS_ANSWER_CARD
                } else {
                    RADIUS_NOTE_CARD
                };

                // Dashed 4-4 connector + 6 DIP endpoint dot linking a Freefall Guide card to its target highlight.
                if item.shape == DrawShape::Card
                    && let Some((from_pt, to_pt)) = find_card_connector(card, items, t)
                {
                    let dash_style = round_stroke_style(factory, true)?;
                    let conn_brush = solid_brush(rt, col.with_alpha(0.78 * opacity))?;
                    // SAFETY: valid render target, brush, and stroke style.
                    unsafe {
                        rt.DrawLine(
                            pt!(from_pt.0, from_pt.1),
                            pt!(to_pt.0, to_pt.1),
                            &conn_brush,
                            1.6,
                            &dash_style,
                        );
                    }
                    // 6 DIP endpoint dot on the target boundary.
                    fill_circle(rt, to_pt.0, to_pt.1, 3.0, col)?;
                    stroke_circle(rt, to_pt.0, to_pt.1, 3.0, Color::WHITE.with_alpha(0.85 * opacity), 1.0)?;
                }

                fill_rounded(
                    rt,
                    Rect::new(card.x, card.y + 5.0, card.w, card.h),
                    radius,
                    Color::BLACK.with_alpha(0.18 * opacity),
                )?;
                fill_rounded(
                    rt,
                    card,
                    radius,
                    palette.material_tint.with_alpha(palette.material_tint.a * opacity),
                )?;
                stroke_rounded(
                    rt,
                    card,
                    radius,
                    palette.hairline.with_alpha(palette.hairline.a * opacity),
                    1.0,
                )?;
                // 3 DIP left accent bar on NoteCard / AnswerCard.
                fill_rounded(rt, Rect::new(card.x + 2.0, card.y + 8.0, 3.0, card.h - 16.0), 1.5, col)?;
                let title = if item.shape == DrawShape::Answer {
                    "Answer"
                } else {
                    "Freefall Guide"
                };
                draw_text(
                    rt,
                    dwrite,
                    title,
                    Rect::new(card.x + 14.0, card.y + 8.0, card.w - 28.0, 18.0),
                    Typography::CAPTION,
                    palette.accent_text.with_alpha(opacity),
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
                let body = item.sanitized_text.as_deref().unwrap_or("");
                draw_text(
                    rt,
                    dwrite,
                    body,
                    Rect::new(card.x + 14.0, card.y + 28.0, card.w - 24.0, card.h - 36.0),
                    Typography::BODY,
                    palette.ink.with_alpha(opacity),
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                    true,
                )?;
            }
            DrawShape::Erase => {}
        }

        // Hover 18x18 close `X` button in upper-left corner.
        if hovered_id == Some(item.id.as_str()) {
            let cr = item.close_rect;
            let cx = cr.x + cr.w * 0.5;
            let cy = cr.y + cr.h * 0.5;
            let r = cr.w * 0.5;
            fill_circle(rt, cx, cy + 1.5, r, Color::BLACK.with_alpha(0.28))?;
            fill_circle(rt, cx, cy, r, palette.surface.with_alpha(0.95))?;
            stroke_circle(rt, cx, cy, r, palette.hairline_strong, 1.0)?;
            draw_text(
                rt,
                dwrite,
                "×",
                cr,
                Typography::LABEL,
                palette.ink,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
        }
    }
    Ok(())
}

/// Finds the nearest highlight target (`Circle`, `Ellipse`, `Box`, or `Highlight`) to a
/// `Freefall Guide` card and returns `(card_edge_point, target_edge_point)` for a dashed connector.
fn find_card_connector(card: Rect, items: &[DrawItem], t: f64) -> Option<((f32, f32), (f32, f32))> {
    struct Candidate {
        dist: f32,
        from: (f32, f32),
        to: (f32, f32),
    }

    let card_cx = card.x + card.w * 0.5;
    let mut best: Option<Candidate> = None;

    for target in items {
        if !matches!(
            target.shape,
            DrawShape::Circle | DrawShape::Ellipse | DrawShape::Box | DrawShape::Highlight
        ) || target.opacity_at(t) <= 0.01
        {
            continue;
        }
        let tb = target.bounds;
        let tcx = tb.x + tb.w * 0.5;
        let tcy = tb.y + tb.h * 0.5;

        // Anchor on the card edge facing the target.
        let card_y = tcy.clamp(card.y + 18.0, card.bottom() - 18.0);
        let card_x = if tcx < card_cx { card.x } else { card.right() };

        // Anchor on the target perimeter facing the card anchor.
        let (tx, ty) = match target.shape {
            DrawShape::Circle | DrawShape::Ellipse => {
                let dx = card_x - tcx;
                let dy = card_y - tcy;
                let angle = dy.atan2(dx);
                let rx = tb.w * 0.5;
                let ry = tb.h * 0.5;
                (tcx + rx * angle.cos(), tcy + ry * angle.sin())
            }
            _ => {
                let bx = if card_x >= tcx { tb.right() } else { tb.x };
                let by = card_y.clamp(tb.y + 8.0, tb.bottom() - 8.0);
                (bx, by)
            }
        };

        let dist = (card_x - tx).hypot(card_y - ty);
        if dist <= 260.0 && best.as_ref().is_none_or(|b| dist < b.dist) {
            best = Some(Candidate {
                dist,
                from: (card_x, card_y),
                to: (tx, ty),
            });
        }
    }

    best.map(|b| (b.from, b.to))
}

unsafe fn draw_arrowhead(
    rt: &ID2D1RenderTarget,
    p0: Point2D,
    p1: Point2D,
    brush: &ID2D1SolidColorBrush,
    stroke_w: f32,
    style: &ID2D1StrokeStyle,
) {
    let angle = (p1.y - p0.y).atan2(p1.x - p0.x) as f32;
    let head_len = (stroke_w * 3.5).clamp(10.0, 22.0);
    let spread = 0.45f32;
    let tip = pt!(p1.x as f32, p1.y as f32);
    let left = pt!(
        tip.X - head_len * (angle - spread).cos(),
        tip.Y - head_len * (angle - spread).sin()
    );
    let right = pt!(
        tip.X - head_len * (angle + spread).cos(),
        tip.Y - head_len * (angle + spread).sin()
    );
    // SAFETY: caller ensures rt and brush are valid.
    unsafe {
        rt.DrawLine(tip, left, brush, stroke_w, style);
        rt.DrawLine(tip, right, brush, stroke_w, style);
    }
}

// ------------------------------------------------------------------ Provider Credential Key Helper

/// Maps a [`ProviderId`] to its exact Windows Credential Manager key name (`Freefall:<KEY>`),
/// or `None` for local/plan/demo providers that do not require an API key.
pub const fn provider_cred_key(provider: ProviderId) -> Option<&'static str> {
    match provider {
        ProviderId::OpenAi => Some("OPENAI_API_KEY"),
        ProviderId::Anthropic => Some("ANTHROPIC_API_KEY"),
        ProviderId::Gemini => Some("GEMINI_API_KEY"),
        ProviderId::OpenRouter => Some("OPENROUTER_API_KEY"),
        ProviderId::DeepSeek => Some("DEEPSEEK_API_KEY"),
        ProviderId::Ollama | ProviderId::ChatGptPlan | ProviderId::Demo => None,
    }
}

/// Mask a secret API key draft for display inside a Direct2D text box.
pub fn mask_secret_display(draft: &str, saved: bool, focused: bool, key_label: &str) -> (String, bool) {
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
                format!("Paste new {key_label} (Ctrl+V)|")
            } else {
                "Saved in Credential Vault — click to replace".to_string()
            },
            true,
        )
    } else {
        (
            if focused {
                format!("Paste {key_label} (Ctrl+V)|")
            } else {
                format!("Click here & paste {key_label} (Ctrl+V)")
            },
            true,
        )
    }
}

// ------------------------------------------------------------------ Onboarding (`720x700` DIP)

#[derive(Debug, Clone, PartialEq)]
pub struct OnboardingVisualState {
    pub step: OnboardingStep,
    pub provider_name: String,
    pub model_name: String,
    pub data_recipient: String,
    pub provider_key_target: String,
    pub has_saved_key: bool,
    pub permissions: [bool; 3],
    pub mic_detail: String,
    pub hotkey_ptt: String,
    pub disclosure_accepted: bool,
    pub can_go_back: bool,
    pub can_skip: bool,
    pub primary_label: String,
    pub hovered_point: Option<(f32, f32)>,
}

impl Default for OnboardingVisualState {
    fn default() -> Self {
        Self {
            step: OnboardingStep::Agent,
            provider_name: "OpenAI".to_string(),
            model_name: "gpt-6-luna".to_string(),
            data_recipient: "OpenAI".to_string(),
            provider_key_target: "Freefall:OPENAI_API_KEY".to_string(),
            has_saved_key: true,
            permissions: [true, true, true],
            mic_detail: String::new(),
            hotkey_ptt: "Ctrl+Space".to_string(),
            disclosure_accepted: false,
            can_go_back: false,
            can_skip: true,
            primary_label: "Continue".to_string(),
            hovered_point: None,
        }
    }
}

/// Computes the interactive disclosure checkbox rect inside the Onboarding layout (`720x700` DIP).
pub fn onboarding_disclosure_checkbox_rect(layout: &OnboardingLayout) -> Rect {
    let c = layout.content;
    let card1 = Rect::new(c.x, c.y, c.w, 126.0);
    let disc = Rect::new(c.x, card1.bottom() + 12.0, c.w, 100.0);
    Rect::new(disc.x + 16.0, disc.y + 68.0, disc.w - 32.0, 24.0)
}

/// Computes the Microphone row's interactive `(Allow Mic…, Refresh)` button rects inside
/// the Onboarding layout (`720x700` DIP). Shared by `draw_onboarding` and `OnboardingHitAreas`.
pub fn onboarding_mic_action_rects(layout: &OnboardingLayout) -> (Rect, Rect) {
    let c = layout.content;
    let card1 = Rect::new(c.x, c.y, c.w, 126.0);
    let disc = Rect::new(c.x, card1.bottom() + 12.0, c.w, 100.0);
    let mic_row_y = disc.bottom() + 12.0 + 47.0;
    let refresh_btn = Rect::new(c.right() - 12.0 - 72.0, mic_row_y + 8.0, 72.0, 24.0);
    let allow_btn = Rect::new(refresh_btn.x - 8.0 - 94.0, mic_row_y + 8.0, 94.0, 24.0);
    (allow_btn, refresh_btn)
}

fn is_hovered(hover: Option<(f32, f32)>, r: Rect) -> bool {
    hover.is_some_and(|(x, y)| r.contains(x, y))
}

/// Renders the `720 x 700` DIP Onboarding window with altitude sky hero, 3-step pills,
/// provider card, interactive disclosure gate, real Windows access checks, and footer buttons.
pub fn draw_onboarding(
    rt: &ID2D1RenderTarget,
    factory: &ID2D1Factory1,
    dwrite: &IDWriteFactory,
    layout: &OnboardingLayout,
    state: &OnboardingVisualState,
    palette: &Palette,
) -> Result<(), String> {
    fill_rounded(rt, layout.window, 0.0, palette.surface_ob)?;

    // Top bar: Freefall brand + 3 step pills.
    draw_drop_mark(rt, factory, Rect::new(24.0, 16.0, 20.0, 20.0), palette)?;
    draw_text(
        rt,
        dwrite,
        "Freefall",
        Rect::new(50.0, 0.0, 100.0, layout.top_bar.h),
        Typography::TITLE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    let current_tab = state.step.tab();
    for (i, tab) in OnboardingTab::ALL.iter().enumerate() {
        let r = layout.step_pills[i];
        let is_active = current_tab == Some(*tab);
        let is_done =
            current_tab.is_some_and(|ct| (*tab as usize) < (ct as usize)) || state.step == OnboardingStep::Practice;
        let bg = if is_active {
            palette.card_on
        } else {
            palette.surface_sunken_ob
        };
        fill_rounded(rt, r, r.h * 0.5, bg)?;
        if is_active {
            stroke_rounded(rt, r, r.h * 0.5, palette.action, 1.2)?;
        }
        let label = if is_done {
            format!("✓ {}", tab.name())
        } else {
            format!("{} {}", tab.number(), tab.name())
        };
        draw_text(
            rt,
            dwrite,
            &label,
            r,
            Typography::LABEL,
            if is_active {
                palette.accent_text
            } else {
                palette.ink2_ob
            },
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // Altitude sky 4-stop gradient hero.
    if layout.hero.h > 0.0 {
        let sky_grad = linear_gradient_brush(
            rt,
            (0.0, layout.hero.y),
            (0.0, layout.hero.bottom()),
            &[
                (0.0, palette.altitude_sky[0]),
                (0.35, palette.altitude_sky[1]),
                (0.70, palette.altitude_sky[2]),
                (1.0, palette.altitude_sky[3]),
            ],
        )?;
        // SAFETY: valid render target and gradient brush.
        unsafe {
            rt.FillRectangle(&to_d2d_rect(layout.hero), &sky_grad);
        }
        draw_drop_mark(
            rt,
            factory,
            Rect::new(layout.hero.x + 28.0, layout.hero.y + 26.0, 42.0, 42.0),
            palette,
        )?;
        let hero_title = match state.step {
            OnboardingStep::Agent => "Meet Freefall for Windows",
            OnboardingStep::Share => "Review what is shared",
            OnboardingStep::Permissions => "Windows access checks",
            OnboardingStep::Voice => "Talk from any app",
            OnboardingStep::Practice => "Ready for your first task",
        };
        draw_text(
            rt,
            dwrite,
            hero_title,
            Rect::new(layout.hero.x + 84.0, layout.hero.y + 24.0, layout.hero.w - 112.0, 34.0),
            Typography::DISPLAY_OB,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            "Native voice, screen guidance, and safe desktop control.",
            Rect::new(layout.hero.x + 84.0, layout.hero.y + 62.0, layout.hero.w - 112.0, 22.0),
            Typography::BODY,
            palette.ink2_ob,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // Content area: Provider card + Disclosure gate + Windows Access checks.
    let c = layout.content;
    let card1 = Rect::new(c.x, c.y, c.w, 126.0);
    fill_rounded(rt, card1, 10.0, palette.card_on)?;
    stroke_rounded(rt, card1, 10.0, palette.action, 1.3)?;
    draw_text(
        rt,
        dwrite,
        &format!("{} — {}", state.provider_name, state.model_name),
        Rect::new(card1.x + 16.0, card1.y + 12.0, card1.w - 140.0, 22.0),
        Typography::TITLE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let cred_badge = Rect::new(card1.right() - 134.0, card1.y + 12.0, 118.0, 22.0);
    fill_rounded(
        rt,
        cred_badge,
        11.0,
        if state.has_saved_key {
            palette.landed.with_alpha(0.16)
        } else {
            palette.hold.with_alpha(0.18)
        },
    )?;
    draw_text(
        rt,
        dwrite,
        if state.has_saved_key {
            "Key in Vault ✓"
        } else {
            "API key needed"
        },
        cred_badge,
        Typography::CAPTION,
        if state.has_saved_key {
            palette.landed_text
        } else {
            palette.hold
        },
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        &format!(
            "Saved in Windows Credential Manager ({}). Never written to disk.",
            state.provider_key_target
        ),
        Rect::new(card1.x + 16.0, card1.y + 42.0, card1.w - 32.0, 22.0),
        Typography::CALLOUT,
        palette.ink2_ob,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        &format!(
            "Data goes to {} · Press {} to talk from any app",
            state.data_recipient, state.hotkey_ptt
        ),
        Rect::new(card1.x + 16.0, card1.y + 68.0, card1.w - 32.0, 22.0),
        Typography::LABEL,
        palette.accent_text,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Disclosure card with 4 DIP left action bar + interactive acceptance checkbox.
    let disc = Rect::new(c.x, card1.bottom() + 12.0, c.w, 100.0);
    let highlight_gate = state.step == OnboardingStep::Share && !state.disclosure_accepted;
    fill_rounded(
        rt,
        disc,
        8.0,
        if highlight_gate {
            palette.card_on
        } else {
            palette.surface_sunken_ob
        },
    )?;
    stroke_rounded(
        rt,
        disc,
        8.0,
        if highlight_gate {
            palette.canopy
        } else {
            palette.hairline
        },
        if highlight_gate { 1.4 } else { 0.8 },
    )?;
    fill_rounded(
        rt,
        Rect::new(disc.x, disc.y + 6.0, 4.0, disc.h - 12.0),
        2.0,
        palette.action,
    )?;
    draw_text(
        rt,
        dwrite,
        "What is shared (required before continuing)",
        Rect::new(disc.x + 16.0, disc.y + 8.0, disc.w - 28.0, 18.0),
        Typography::HEADLINE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "Windows draws a yellow border while screen capture is active. Press Esc twice at any time to stop immediately.",
        Rect::new(disc.x + 16.0, disc.y + 28.0, disc.w - 28.0, 34.0),
        Typography::CALLOUT,
        palette.ink2_ob,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        true,
    )?;

    let check_row = onboarding_disclosure_checkbox_rect(layout);
    let check_box = Rect::new(check_row.x, check_row.y + 3.0, 18.0, 18.0);
    fill_rounded(
        rt,
        check_box,
        4.0,
        if state.disclosure_accepted {
            palette.canopy
        } else {
            palette.surface
        },
    )?;
    stroke_rounded(
        rt,
        check_box,
        4.0,
        if state.disclosure_accepted {
            palette.canopy
        } else {
            palette.hairline_strong
        },
        1.1,
    )?;
    if state.disclosure_accepted {
        draw_text(
            rt,
            dwrite,
            "✓",
            check_box,
            Typography::CAPTION,
            Color::WHITE,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }
    draw_text(
        rt,
        dwrite,
        &format!(
            "I understand screen frames and voice go to {} while active",
            state.data_recipient
        ),
        Rect::new(check_box.right() + 10.0, check_row.y, check_row.w - 28.0, check_row.h),
        Typography::LABEL,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Windows Access checks (3 rows, driven by real probed status).
    let focuses = PermissionFocus::rows(&state.permissions);
    let (ob_allow_mic_btn, ob_refresh_perms_btn) = onboarding_mic_action_rects(layout);
    let mic_sub = if !state.mic_detail.is_empty() {
        state.mic_detail.as_str()
    } else if state.permissions[1] {
        "24 kHz mono capture ready"
    } else {
        "Microphone unavailable or denied in Windows Privacy Settings"
    };
    let perm_labels = [
        (
            "Screen Capture",
            if state.permissions[0] {
                "Windows.Graphics.Capture supported"
            } else {
                "Windows.Graphics.Capture unavailable on this system"
            },
        ),
        ("Microphone (WASAPI)", mic_sub),
        (
            "Desktop Control (UIA)",
            "Standard apps ready (Admin apps isolated by UIPI)",
        ),
    ];
    let mut py = disc.bottom() + 12.0;
    for (i, (title, sub)) in perm_labels.iter().enumerate() {
        let row = Rect::new(c.x, py, c.w, 40.0);
        fill_rounded(rt, row, 8.0, palette.surface_sunken_ob)?;
        let badge_col = match focuses[i] {
            PermissionFocus::Done => palette.landed,
            PermissionFocus::Current => palette.canopy,
            PermissionFocus::Waiting => palette.ink3,
        };
        fill_circle(rt, row.x + 18.0, row.y + 20.0, 5.0, badge_col)?;
        let sub_w = if i == 1 {
            (ob_allow_mic_btn.x - (row.x + 34.0) - 8.0).max(120.0)
        } else {
            row.w - 48.0
        };
        draw_text(
            rt,
            dwrite,
            title,
            Rect::new(row.x + 34.0, row.y + 3.0, 220.0, 18.0),
            Typography::HEADLINE,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            sub,
            Rect::new(row.x + 34.0, row.y + 20.0, sub_w, 16.0),
            Typography::CAPTION,
            palette.ink2_ob,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        if i == 1 {
            draw_settings_button_hover(
                rt,
                dwrite,
                ob_allow_mic_btn,
                "Allow Mic…",
                !state.permissions[1],
                is_hovered(state.hovered_point, ob_allow_mic_btn),
                palette,
            )?;
            draw_settings_button_hover(
                rt,
                dwrite,
                ob_refresh_perms_btn,
                "Refresh",
                false,
                is_hovered(state.hovered_point, ob_refresh_perms_btn),
                palette,
            )?;
        }
        py = row.bottom() + 7.0;
    }

    // Footer buttons (`Back`, `Skip`, `Continue` / `Finish`).
    fill_rounded(
        rt,
        Rect::new(0.0, layout.footer.y, layout.window.w, 1.0),
        0.0,
        palette.hairline,
    )?;
    let back_hover = state.can_go_back && is_hovered(state.hovered_point, layout.back_btn);
    fill_rounded(
        rt,
        layout.back_btn,
        7.0,
        if back_hover {
            palette.canopy_soft
        } else {
            palette.surface_sunken_ob
        },
    )?;
    if back_hover {
        stroke_rounded(rt, layout.back_btn, 7.0, palette.canopy.with_alpha(0.5), 0.9)?;
    }
    draw_text(
        rt,
        dwrite,
        "Back",
        layout.back_btn,
        Typography::LABEL,
        if state.can_go_back { palette.ink2 } else { palette.ink3 },
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    if state.can_skip {
        if is_hovered(state.hovered_point, layout.skip_btn) {
            fill_rounded(rt, layout.skip_btn, 7.0, palette.ink.with_alpha(0.06))?;
        }
        draw_text(
            rt,
            dwrite,
            "Skip",
            layout.skip_btn,
            Typography::LABEL,
            palette.ink2,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }
    let primary_enabled = state.step != OnboardingStep::Share || state.disclosure_accepted;
    let primary_hover = primary_enabled && is_hovered(state.hovered_point, layout.primary_btn);
    fill_rounded(
        rt,
        layout.primary_btn,
        7.0,
        if primary_hover {
            palette.canopy_hi
        } else if primary_enabled {
            palette.action
        } else {
            palette.ink3.with_alpha(0.45)
        },
    )?;
    draw_text(
        rt,
        dwrite,
        &state.primary_label,
        layout.primary_btn,
        Typography::LABEL,
        Color::WHITE,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    Ok(())
}

// ------------------------------------------------------------------ Settings (`700x520` DIP, 7 Interactive Tabs)

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsVisualState {
    pub active_section: usize,
    pub settings: AppSettings,
    pub provider_key_saved: bool,
    pub ask_before_acting: bool,
    pub mic_status: String,
    pub mic_privacy_denied: bool,
    pub mic_level_test: Option<f32>,
    pub mic_check_counter: u32,
    pub mic_devices: Vec<String>,
    pub selected_mic_name: String,
    pub tts_test_status: String,
    pub hotkey_status: String,
    pub running_apps: Vec<String>,
    pub update_status: String,
    pub model_draft: String,
    pub model_focused: bool,
    pub key_draft: String,
    pub key_focused: bool,
    pub hovered_point: Option<(f32, f32)>,
}

impl Default for SettingsVisualState {
    fn default() -> Self {
        let settings = AppSettings::default();
        let model_draft = settings.model.clone();
        Self {
            active_section: 3, // Safety tab by default
            settings,
            provider_key_saved: true,
            ask_before_acting: true,
            mic_status: "Microphone ready (WASAPI 24 kHz mono)".to_string(),
            mic_privacy_denied: false,
            mic_level_test: None,
            mic_check_counter: 0,
            mic_devices: Vec::new(),
            selected_mic_name: String::new(),
            tts_test_status: "Verify audio playback on default output device".to_string(),
            hotkey_status: "All global shortcuts clear — no conflicts detected".to_string(),
            running_apps: vec![
                "Code.exe".to_string(),
                "chrome.exe".to_string(),
                "notepad.exe".to_string(),
            ],
            update_status: "Click Check for Updates to query signed GitHub releases.".to_string(),
            model_draft,
            model_focused: false,
            key_draft: String::new(),
            key_focused: false,
            hovered_point: None,
        }
    }
}

/// Shared hit-testable geometry for all 7 Settings tabs (`700 x 520` DIP).
/// Both `draw_settings` and `freefall_app.rs` use this exact layout so drawing and clicks never drift.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingsPaneGeometry {
    pub close_btn: Rect,
    // Tab 0: General
    pub gen_mode_segments: [Rect; 4],
    pub gen_speed_segments: [Rect; 3],
    pub gen_show_buddy_toggle: Rect,
    pub gen_follow_cursor_toggle: Rect,
    pub gen_draw_enabled_toggle: Rect,
    pub gen_draw_visible_toggle: Rect,
    pub gen_autostart_toggle: Rect,
    pub gen_rerun_onboarding_btn: Rect,
    // Tab 1: Voice
    pub voice_tts_toggle: Rect,
    pub voice_tts_engine_segments: [Rect; 3],
    pub voice_test_reply_btn: Rect,
    pub voice_stt_engine_segments: [Rect; 2],
    pub voice_mic_select_btn: Rect,
    pub voice_allow_mic_btn: Rect,
    pub voice_test_mic_btn: Rect,
    pub voice_refresh_mic_btn: Rect,
    // Tab 2: Models
    pub models_provider_pills: [Rect; 8],
    pub models_name_input: Rect,
    pub models_name_apply_btn: Rect,
    pub models_key_input: Rect,
    pub models_save_key_btn: Rect,
    // Tab 3: Safety
    pub safety_drive_toggle: Rect,
    pub safety_ask_toggle: Rect,
    pub safety_countdown_minus: Rect,
    pub safety_countdown_plus: Rect,
    pub safety_tolerance_segments: [Rect; 3],
    // Tab 4: Shortcuts
    pub shortcuts_check_btn: Rect,
    // Tab 5: Privacy
    pub privacy_scope_segments: [Rect; 2],
    pub privacy_refresh_apps_btn: Rect,
    pub privacy_app_rows: [Rect; 5],
    pub privacy_see_freefall_toggle: Rect,
    pub privacy_remember_toggle: Rect,
    pub privacy_clear_memory_btn: Rect,
    // Tab 6: About
    pub about_check_updates_btn: Rect,
}

impl SettingsPaneGeometry {
    pub fn compute(layout: &SettingsLayout) -> Self {
        let p = layout.pane.inset(22.0, 18.0);
        let close_btn = Rect::new(p.right() - 64.0, p.y, 64.0, 26.0);

        // --- Tab 0: General ---
        let g_c1 = Rect::new(p.x, p.y + 34.0, p.w, 108.0);
        let g_mode_track = Rect::new(g_c1.right() - 14.0 - 280.0, g_c1.y + 34.0, 280.0, 26.0);
        let gm_w = g_mode_track.w / 4.0;
        let gen_mode_segments = [
            Rect::new(g_mode_track.x, g_mode_track.y, gm_w, g_mode_track.h),
            Rect::new(g_mode_track.x + gm_w, g_mode_track.y, gm_w, g_mode_track.h),
            Rect::new(g_mode_track.x + gm_w * 2.0, g_mode_track.y, gm_w, g_mode_track.h),
            Rect::new(g_mode_track.x + gm_w * 3.0, g_mode_track.y, gm_w, g_mode_track.h),
        ];
        let g_spd_track = Rect::new(g_c1.right() - 14.0 - 228.0, g_c1.y + 70.0, 228.0, 26.0);
        let gs_w = g_spd_track.w / 3.0;
        let gen_speed_segments = [
            Rect::new(g_spd_track.x, g_spd_track.y, gs_w, g_spd_track.h),
            Rect::new(g_spd_track.x + gs_w, g_spd_track.y, gs_w, g_spd_track.h),
            Rect::new(g_spd_track.x + gs_w * 2.0, g_spd_track.y, gs_w, g_spd_track.h),
        ];
        let g_c2 = Rect::new(p.x, g_c1.bottom() + 12.0, p.w, 164.0);
        let gen_show_buddy_toggle = Rect::new(g_c2.right() - 54.0, g_c2.y + 34.0, 40.0, 22.0);
        let gen_follow_cursor_toggle = Rect::new(g_c2.right() - 54.0, g_c2.y + 66.0, 40.0, 22.0);
        let gen_draw_enabled_toggle = Rect::new(g_c2.right() - 54.0, g_c2.y + 98.0, 40.0, 22.0);
        let gen_draw_visible_toggle = Rect::new(g_c2.right() - 54.0, g_c2.y + 130.0, 40.0, 22.0);
        let g_c3 = Rect::new(p.x, g_c2.bottom() + 12.0, p.w, 102.0);
        let gen_autostart_toggle = Rect::new(g_c3.right() - 54.0, g_c3.y + 34.0, 40.0, 22.0);
        let gen_rerun_onboarding_btn = Rect::new(g_c3.right() - 174.0, g_c3.y + 66.0, 160.0, 26.0);

        // --- Tab 1: Voice ---
        let v_c1 = Rect::new(p.x, p.y + 34.0, p.w, 138.0);
        let voice_tts_toggle = Rect::new(v_c1.right() - 54.0, v_c1.y + 32.0, 40.0, 22.0);
        let v_tts_track = Rect::new(v_c1.right() - 14.0 - 258.0, v_c1.y + 64.0, 258.0, 26.0);
        let vt_w = v_tts_track.w / 3.0;
        let voice_tts_engine_segments = [
            Rect::new(v_tts_track.x, v_tts_track.y, vt_w, v_tts_track.h),
            Rect::new(v_tts_track.x + vt_w, v_tts_track.y, vt_w, v_tts_track.h),
            Rect::new(v_tts_track.x + vt_w * 2.0, v_tts_track.y, vt_w, v_tts_track.h),
        ];
        let voice_test_reply_btn = Rect::new(v_c1.right() - 150.0, v_c1.y + 100.0, 136.0, 26.0);

        let v_c2 = Rect::new(p.x, v_c1.bottom() + 10.0, p.w, 98.0);
        let v_stt_track = Rect::new(v_c2.right() - 14.0 - 220.0, v_c2.y + 32.0, 220.0, 26.0);
        let vs_w = v_stt_track.w / 2.0;
        let voice_stt_engine_segments = [
            Rect::new(v_stt_track.x, v_stt_track.y, vs_w, v_stt_track.h),
            Rect::new(v_stt_track.x + vs_w, v_stt_track.y, vs_w, v_stt_track.h),
        ];
        let v_c3 = Rect::new(p.x, v_c2.bottom() + 10.0, p.w, 146.0);
        let voice_mic_select_btn = Rect::new(v_c3.right() - 14.0 - 108.0, v_c3.y + 51.0, 108.0, 22.0);
        let mic_btn_y = v_c3.y + 106.0;
        let voice_allow_mic_btn = Rect::new(v_c3.x + 14.0, mic_btn_y, 148.0, 26.0);
        let voice_test_mic_btn = Rect::new(voice_allow_mic_btn.right() + 10.0, mic_btn_y, 96.0, 26.0);
        let voice_refresh_mic_btn = Rect::new(voice_test_mic_btn.right() + 10.0, mic_btn_y, 88.0, 26.0);

        // --- Tab 2: Models ---
        let m_c1 = Rect::new(p.x, p.y + 34.0, p.w, 114.0);
        let pill_gap = 8.0;
        let pill_w = (m_c1.w - 28.0 - pill_gap * 3.0) / 4.0;
        let pill_h = 28.0;
        let mut models_provider_pills = [Rect::ZERO; 8];
        for (i, slot) in models_provider_pills.iter_mut().enumerate() {
            let col = (i % 4) as f32;
            let row = (i / 4) as f32;
            *slot = Rect::new(
                m_c1.x + 14.0 + col * (pill_w + pill_gap),
                m_c1.y + 34.0 + row * (pill_h + 8.0),
                pill_w,
                pill_h,
            );
        }
        let m_c2 = Rect::new(p.x, m_c1.bottom() + 12.0, p.w, 114.0);
        let models_name_apply_btn = Rect::new(m_c2.right() - 74.0, m_c2.y + 34.0, 60.0, 26.0);
        let models_name_input = Rect::new(models_name_apply_btn.x - 8.0 - 230.0, m_c2.y + 34.0, 230.0, 26.0);
        let m_c3 = Rect::new(p.x, m_c2.bottom() + 12.0, p.w, 120.0);
        let models_key_input = Rect::new(m_c3.x + 14.0, m_c3.y + 80.0, m_c3.w - 118.0, 26.0);
        let models_save_key_btn = Rect::new(m_c3.right() - 96.0, m_c3.y + 80.0, 82.0, 26.0);

        // --- Tab 3: Safety ---
        let s_c1 = Rect::new(p.x, p.y + 34.0, p.w, 184.0);
        let safety_drive_toggle = Rect::new(s_c1.right() - 54.0, s_c1.y + 34.0, 40.0, 22.0);
        let safety_ask_toggle = Rect::new(s_c1.right() - 54.0, s_c1.y + 70.0, 40.0, 22.0);
        let safety_countdown_plus = Rect::new(s_c1.right() - 40.0, s_c1.y + 106.0, 26.0, 26.0);
        let safety_countdown_minus = Rect::new(safety_countdown_plus.x - 46.0 - 26.0, s_c1.y + 106.0, 26.0, 26.0);
        let s_tol_track = Rect::new(s_c1.right() - 14.0 - 228.0, s_c1.y + 144.0, 228.0, 26.0);
        let st_w = s_tol_track.w / 3.0;
        let safety_tolerance_segments = [
            Rect::new(s_tol_track.x, s_tol_track.y, st_w, s_tol_track.h),
            Rect::new(s_tol_track.x + st_w, s_tol_track.y, st_w, s_tol_track.h),
            Rect::new(s_tol_track.x + st_w * 2.0, s_tol_track.y, st_w, s_tol_track.h),
        ];

        // --- Tab 4: Shortcuts ---
        let k_c1 = Rect::new(p.x, p.y + 34.0, p.w, 174.0);
        let k_c2 = Rect::new(p.x, k_c1.bottom() + 12.0, p.w, 110.0);
        let shortcuts_check_btn = Rect::new(k_c2.right() - 146.0, k_c2.y + 68.0, 132.0, 26.0);

        // --- Tab 5: Privacy ---
        let pr_c1 = Rect::new(p.x, p.y + 34.0, p.w, 232.0);
        let pr_scope_track = Rect::new(pr_c1.right() - 14.0 - 252.0, pr_c1.y + 34.0, 252.0, 26.0);
        let prs_w = pr_scope_track.w / 2.0;
        let privacy_scope_segments = [
            Rect::new(pr_scope_track.x, pr_scope_track.y, prs_w, pr_scope_track.h),
            Rect::new(pr_scope_track.x + prs_w, pr_scope_track.y, prs_w, pr_scope_track.h),
        ];
        let privacy_refresh_apps_btn = Rect::new(pr_c1.right() - 86.0, pr_c1.y + 68.0, 72.0, 22.0);
        let mut privacy_app_rows = [Rect::ZERO; 5];
        for (i, slot) in privacy_app_rows.iter_mut().enumerate() {
            *slot = Rect::new(pr_c1.x + 14.0, pr_c1.y + 96.0 + i as f32 * 26.0, pr_c1.w - 28.0, 23.0);
        }
        let pr_c2 = Rect::new(p.x, pr_c1.bottom() + 12.0, p.w, 148.0);
        let privacy_see_freefall_toggle = Rect::new(pr_c2.right() - 54.0, pr_c2.y + 34.0, 40.0, 22.0);
        let privacy_remember_toggle = Rect::new(pr_c2.right() - 54.0, pr_c2.y + 68.0, 40.0, 22.0);
        let privacy_clear_memory_btn = Rect::new(pr_c2.right() - 130.0, pr_c2.y + 106.0, 116.0, 26.0);

        // --- Tab 6: About ---
        let ab_c1 = Rect::new(p.x, p.y + 34.0, p.w, 146.0);
        let ab_c2 = Rect::new(p.x, ab_c1.bottom() + 12.0, p.w, 130.0);
        let about_check_updates_btn = Rect::new(ab_c2.x + 14.0, ab_c2.y + 84.0, 148.0, 28.0);

        Self {
            close_btn,
            gen_mode_segments,
            gen_speed_segments,
            gen_show_buddy_toggle,
            gen_follow_cursor_toggle,
            gen_draw_enabled_toggle,
            gen_draw_visible_toggle,
            gen_autostart_toggle,
            gen_rerun_onboarding_btn,
            voice_tts_toggle,
            voice_tts_engine_segments,
            voice_test_reply_btn,
            voice_stt_engine_segments,
            voice_mic_select_btn,
            voice_allow_mic_btn,
            voice_test_mic_btn,
            voice_refresh_mic_btn,
            models_provider_pills,
            models_name_input,
            models_name_apply_btn,
            models_key_input,
            models_save_key_btn,
            safety_drive_toggle,
            safety_ask_toggle,
            safety_countdown_minus,
            safety_countdown_plus,
            safety_tolerance_segments,
            shortcuts_check_btn,
            privacy_scope_segments,
            privacy_refresh_apps_btn,
            privacy_app_rows,
            privacy_see_freefall_toggle,
            privacy_remember_toggle,
            privacy_clear_memory_btn,
            about_check_updates_btn,
        }
    }
}

fn draw_settings_card(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    card: Rect,
    heading: &str,
    palette: &Palette,
) -> Result<(), String> {
    fill_rounded(rt, card, 10.0, palette.surface_sunken)?;
    stroke_rounded(rt, card, 10.0, palette.hairline, 0.8)?;
    draw_text(
        rt,
        dwrite,
        heading,
        Rect::new(card.x + 14.0, card.y + 10.0, card.w - 28.0, 18.0),
        Typography::CAPTION,
        palette.accent_text,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )
}

fn draw_segmented_control(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    segments: &[Rect],
    labels: &[&str],
    selected_idx: usize,
    disabled_idx: Option<usize>,
    palette: &Palette,
) -> Result<(), String> {
    if segments.is_empty() {
        return Ok(());
    }
    let track = Rect::new(
        segments[0].x,
        segments[0].y,
        segments[segments.len() - 1].right() - segments[0].x,
        segments[0].h,
    );
    fill_rounded(rt, track, track.h * 0.5, palette.surface)?;
    stroke_rounded(rt, track, track.h * 0.5, palette.hairline, 0.8)?;
    for (i, (&seg, &label)) in segments.iter().zip(labels.iter()).enumerate() {
        let is_active = i == selected_idx;
        let is_disabled = disabled_idx == Some(i);
        if is_active {
            let pill = seg.inset(2.0, 2.0);
            fill_rounded(rt, pill, pill.h * 0.5, palette.canopy)?;
        }
        let col = if is_disabled {
            palette.ink3
        } else if is_active {
            Color::WHITE
        } else {
            palette.ink2
        };
        draw_text(
            rt,
            dwrite,
            label,
            seg,
            Typography::CAPTION,
            col,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }
    Ok(())
}

fn draw_settings_button(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    rect: Rect,
    label: &str,
    primary: bool,
    palette: &Palette,
) -> Result<(), String> {
    draw_settings_button_hover(rt, dwrite, rect, label, primary, false, palette)
}

fn draw_settings_button_hover(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    rect: Rect,
    label: &str,
    primary: bool,
    hovered: bool,
    palette: &Palette,
) -> Result<(), String> {
    if primary {
        fill_rounded(rt, rect, 6.0, if hovered { palette.canopy_hi } else { palette.canopy })?;
        if hovered {
            stroke_rounded(rt, rect, 6.0, Color::WHITE.with_alpha(0.45), 1.0)?;
        }
        draw_text(
            rt,
            dwrite,
            label,
            rect,
            Typography::CAPTION,
            Color::WHITE,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )
    } else {
        fill_rounded(
            rt,
            rect,
            6.0,
            if hovered { palette.canopy_soft } else { palette.surface },
        )?;
        stroke_rounded(
            rt,
            rect,
            6.0,
            if hovered {
                palette.canopy.with_alpha(0.65)
            } else {
                palette.hairline_strong
            },
            if hovered { 1.1 } else { 0.9 },
        )?;
        draw_text(
            rt,
            dwrite,
            label,
            rect,
            Typography::CAPTION,
            if hovered { palette.accent_text } else { palette.ink },
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )
    }
}

fn draw_settings_toggle_row(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    card: Rect,
    toggle_rect: Rect,
    label: &str,
    on: bool,
    palette: &Palette,
) -> Result<(), String> {
    draw_settings_toggle_row_hover(rt, dwrite, card, toggle_rect, label, on, false, palette)
}

#[allow(clippy::too_many_arguments)]
fn draw_settings_toggle_row_hover(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    card: Rect,
    toggle_rect: Rect,
    label: &str,
    on: bool,
    hovered: bool,
    palette: &Palette,
) -> Result<(), String> {
    draw_text(
        rt,
        dwrite,
        label,
        Rect::new(
            card.x + 14.0,
            toggle_rect.y,
            (toggle_rect.x - card.x - 24.0).max(80.0),
            toggle_rect.h,
        ),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_toggle_switch(rt, toggle_rect, on, palette)?;
    if hovered {
        stroke_rounded(
            rt,
            toggle_rect,
            toggle_rect.h * 0.5,
            palette.canopy.with_alpha(0.7),
            1.2,
        )?;
    }
    Ok(())
}

/// Renders the `700 x 520` DIP Settings window (`170` DIP left nav rail + all 7 distinct right panes).
pub fn draw_settings(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    layout: &SettingsLayout,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    fill_rounded(rt, layout.window, 0.0, palette.surface)?;
    fill_rounded(rt, layout.nav_rail, 0.0, palette.surface_sunken)?;
    fill_rounded(
        rt,
        Rect::new(layout.nav_rail.right(), 0.0, 1.0, layout.window.h),
        0.0,
        palette.hairline,
    )?;

    let nav_names = ["General", "Voice", "Models", "Safety", "Shortcuts", "Privacy", "About"];
    let active = state.active_section.min(nav_names.len() - 1);
    for (i, (r, name)) in layout.nav_items.iter().zip(nav_names.iter()).enumerate() {
        let selected = i == active;
        let hovered = !selected && is_hovered(state.hovered_point, *r);
        if selected {
            fill_rounded(rt, *r, 7.0, palette.canopy_soft)?;
            fill_rounded(rt, Rect::new(r.x, r.y + 7.0, 3.0, r.h - 14.0), 1.5, palette.canopy)?;
        } else if hovered {
            fill_rounded(rt, *r, 7.0, palette.ink.with_alpha(0.06))?;
        }
        draw_text(
            rt,
            dwrite,
            name,
            Rect::new(r.x + 12.0, r.y, r.w - 16.0, r.h),
            Typography::HEADLINE,
            if selected {
                palette.accent_text
            } else if hovered {
                palette.ink
            } else {
                palette.ink2
            },
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    let p = layout.pane.inset(22.0, 18.0);
    let geom = SettingsPaneGeometry::compute(layout);
    let title = format!("Settings — {}", nav_names[active]);
    draw_text(
        rt,
        dwrite,
        &title,
        Rect::new(p.x, p.y, p.w - 74.0, 26.0),
        Typography::TITLE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button_hover(
        rt,
        dwrite,
        geom.close_btn,
        "Close",
        false,
        is_hovered(state.hovered_point, geom.close_btn),
        palette,
    )?;

    match active {
        0 => draw_settings_general(rt, dwrite, p, &geom, state, palette),
        1 => draw_settings_voice(rt, dwrite, p, &geom, state, palette),
        2 => draw_settings_models(rt, dwrite, p, &geom, state, palette),
        3 => draw_settings_safety(rt, dwrite, p, &geom, state, palette),
        4 => draw_settings_shortcuts(rt, dwrite, p, &geom, state, palette),
        5 => draw_settings_privacy(rt, dwrite, p, &geom, state, palette),
        _ => draw_settings_about(rt, dwrite, p, &geom, state, palette),
    }
}

fn draw_settings_general(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 108.0);
    draw_settings_card(rt, dwrite, c1, "Mode & Speed", palette)?;
    draw_text(
        rt,
        dwrite,
        "Input Mode",
        Rect::new(c1.x + 14.0, geom.gen_mode_segments[0].y, 160.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let mode_idx = match state.settings.mode {
        Mode::DryRun => 0,
        Mode::Background => 1,
        Mode::Drive => 2,
        Mode::Guide => 3,
    };
    draw_segmented_control(
        rt,
        dwrite,
        &geom.gen_mode_segments,
        &["Dry-run", "Background", "Drive", "Guide"],
        mode_idx,
        (!state.settings.drive_consent).then_some(2),
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "Mouse & Action Speed",
        Rect::new(c1.x + 14.0, geom.gen_speed_segments[0].y, 190.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let spd_idx = match state.settings.speed {
        FlightSpeed::Slow => 0,
        FlightSpeed::Normal => 1,
        FlightSpeed::Fast => 2,
    };
    draw_segmented_control(
        rt,
        dwrite,
        &geom.gen_speed_segments,
        &["Deliberate", "Balanced", "Fast"],
        spd_idx,
        None,
        palette,
    )?;

    let c2 = Rect::new(p.x, c1.bottom() + 12.0, p.w, 164.0);
    draw_settings_card(rt, dwrite, c2, "Companion & Drawings", palette)?;
    draw_settings_toggle_row_hover(
        rt,
        dwrite,
        c2,
        geom.gen_show_buddy_toggle,
        "Show the buddy",
        state.settings.show_buddy,
        is_hovered(state.hovered_point, geom.gen_show_buddy_toggle),
        palette,
    )?;
    draw_settings_toggle_row_hover(
        rt,
        dwrite,
        c2,
        geom.gen_follow_cursor_toggle,
        "Follow cursor when idle",
        state.settings.follow_cursor,
        is_hovered(state.hovered_point, geom.gen_follow_cursor_toggle),
        palette,
    )?;
    draw_settings_toggle_row_hover(
        rt,
        dwrite,
        c2,
        geom.gen_draw_enabled_toggle,
        "Let Freefall draw on screen",
        state.settings.draw_enabled,
        is_hovered(state.hovered_point, geom.gen_draw_enabled_toggle),
        palette,
    )?;
    draw_settings_toggle_row_hover(
        rt,
        dwrite,
        c2,
        geom.gen_draw_visible_toggle,
        "Let model see drawings",
        state.settings.draw_visible,
        is_hovered(state.hovered_point, geom.gen_draw_visible_toggle),
        palette,
    )?;

    let c3 = Rect::new(p.x, c2.bottom() + 12.0, p.w, 102.0);
    draw_settings_card(rt, dwrite, c3, "Startup & Setup", palette)?;
    draw_settings_toggle_row_hover(
        rt,
        dwrite,
        c3,
        geom.gen_autostart_toggle,
        "Open Freefall at Windows sign-in (HKCU\\...\\Run)",
        state.settings.open_at_login,
        is_hovered(state.hovered_point, geom.gen_autostart_toggle),
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "First-run walkthrough & permissions",
        Rect::new(c3.x + 14.0, geom.gen_rerun_onboarding_btn.y, 260.0, 26.0),
        Typography::CALLOUT,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button_hover(
        rt,
        dwrite,
        geom.gen_rerun_onboarding_btn,
        "Run onboarding again",
        false,
        is_hovered(state.hovered_point, geom.gen_rerun_onboarding_btn),
        palette,
    )
}

fn draw_settings_voice(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 138.0);
    draw_settings_card(rt, dwrite, c1, "Spoken Replies (TTS)", palette)?;
    draw_settings_toggle_row_hover(
        rt,
        dwrite,
        c1,
        geom.voice_tts_toggle,
        "Speak replies (TTS)",
        state.settings.tts_enabled,
        is_hovered(state.hovered_point, geom.voice_tts_toggle),
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "TTS Engine",
        Rect::new(c1.x + 14.0, geom.voice_tts_engine_segments[0].y, 140.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let tts_idx = if !state.settings.tts_enabled {
        0
    } else {
        match state.settings.tts_engine {
            TtsEngine::WindowsSpeech => 1,
            TtsEngine::OpenAi => 2,
        }
    };
    draw_segmented_control(
        rt,
        dwrite,
        &geom.voice_tts_engine_segments,
        &["Off", "Windows Speech", "OpenAI"],
        tts_idx,
        None,
        palette,
    )?;
    let tts_status_color = if state.tts_test_status.starts_with("Played") {
        palette.landed_text
    } else if state.tts_test_status.starts_with("TTS error") || state.tts_test_status.starts_with("No OPENAI_API_KEY") {
        palette.hold
    } else {
        palette.ink2
    };
    draw_text(
        rt,
        dwrite,
        &state.tts_test_status,
        Rect::new(
            c1.x + 14.0,
            geom.voice_test_reply_btn.y,
            (geom.voice_test_reply_btn.x - (c1.x + 22.0)).max(200.0),
            26.0,
        ),
        Typography::CAPTION,
        tts_status_color,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button_hover(
        rt,
        dwrite,
        geom.voice_test_reply_btn,
        "Play a test reply",
        true,
        is_hovered(state.hovered_point, geom.voice_test_reply_btn),
        palette,
    )?;

    let c2 = Rect::new(p.x, c1.bottom() + 10.0, p.w, 98.0);
    draw_settings_card(rt, dwrite, c2, "Speech-to-Text (STT)", palette)?;
    draw_text(
        rt,
        dwrite,
        "STT Engine",
        Rect::new(c2.x + 14.0, geom.voice_stt_engine_segments[0].y, 160.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let stt_idx = match state.settings.stt_engine {
        SttEngine::Cloud => 0,
        SttEngine::LocalWhisper => 1,
    };
    draw_segmented_control(
        rt,
        dwrite,
        &geom.voice_stt_engine_segments,
        &["Cloud OpenAI", "Local Whisper"],
        stt_idx,
        None,
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "Active STT model",
        Rect::new(c2.x + 14.0, c2.y + 66.0, 140.0, 20.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        &state.settings.stt_model,
        Rect::new(c2.x + 160.0, c2.y + 66.0, c2.w - 174.0, 20.0),
        Typography::MONO_STRONG,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    let c3 = Rect::new(p.x, c2.bottom() + 10.0, p.w, 146.0);
    draw_settings_card(rt, dwrite, c3, "Microphone (WASAPI)", palette)?;
    let lower_status = state.mic_status.to_ascii_lowercase();
    let mic_ok = !state.mic_privacy_denied
        && (lower_status.contains("ready") || lower_status.contains("working") || lower_status.contains("active"));
    let dot_col = if state.mic_privacy_denied {
        palette.cutaway
    } else if mic_ok {
        palette.landed
    } else {
        palette.hold
    };
    fill_circle(rt, c3.x + 20.0, c3.y + 42.0, 4.5, dot_col)?;
    draw_text(
        rt,
        dwrite,
        &state.mic_status,
        Rect::new(c3.x + 32.0, c3.y + 32.0, c3.w - 46.0, 20.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Active device subtitle + clickable Switch Mic button (macOS microphone picker parity).
    let show_mic_switch = !state.mic_devices.is_empty();
    let device_line = if !state.selected_mic_name.is_empty() {
        if show_mic_switch {
            format!("Mic: {} ({} active)", state.selected_mic_name, state.mic_devices.len())
        } else {
            format!("Mic: {}", state.selected_mic_name)
        }
    } else if state.mic_privacy_denied {
        "Enable desktop app microphone access in Windows Privacy > Microphone".to_string()
    } else {
        "Click Test Mic to verify live WASAPI capture level".to_string()
    };
    let device_text_w = if show_mic_switch {
        (geom.voice_mic_select_btn.x - (c3.x + 14.0) - 8.0).max(80.0)
    } else {
        c3.w - 28.0
    };
    draw_text(
        rt,
        dwrite,
        &device_line,
        Rect::new(c3.x + 14.0, c3.y + 54.0, device_text_w, 16.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    if show_mic_switch {
        draw_settings_button_hover(
            rt,
            dwrite,
            geom.voice_mic_select_btn,
            "Switch Mic ▸",
            false,
            is_hovered(state.hovered_point, geom.voice_mic_select_btn),
            palette,
        )?;
    }

    // Live / test RMS level bar.
    let bar_track = Rect::new(c3.x + 14.0, c3.y + 78.0, c3.w - 128.0, 12.0);
    fill_rounded(rt, bar_track, 6.0, palette.surface)?;
    stroke_rounded(rt, bar_track, 6.0, palette.hairline, 0.8)?;
    let (level_label, level_col) = if let Some(lvl) = state.mic_level_test {
        let clamped = lvl.clamp(0.0, 1.0);
        let fill_w = (bar_track.w * clamped).max(if clamped > 0.005 { 6.0 } else { 0.0 });
        let fill_col = if clamped >= 0.04 {
            palette.landed
        } else {
            palette.canopy
        };
        if fill_w > 0.5 {
            fill_rounded(
                rt,
                Rect::new(bar_track.x, bar_track.y, fill_w, bar_track.h),
                6.0,
                fill_col,
            )?;
        }
        let pct = (clamped * 100.0).round() as u32;
        (format!("Peak {pct}%"), fill_col)
    } else {
        ("Not tested".to_string(), palette.ink3)
    };
    draw_text(
        rt,
        dwrite,
        &level_label,
        Rect::new(bar_track.right() + 10.0, c3.y + 74.0, 96.0, 20.0),
        Typography::MONO,
        level_col,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // 3 non-overlapping action buttons: Allow Microphone…, Test Mic, Refresh.
    draw_settings_button_hover(
        rt,
        dwrite,
        geom.voice_allow_mic_btn,
        "Allow Microphone…",
        state.mic_privacy_denied,
        is_hovered(state.hovered_point, geom.voice_allow_mic_btn),
        palette,
    )?;
    draw_settings_button_hover(
        rt,
        dwrite,
        geom.voice_test_mic_btn,
        "Test Mic",
        false,
        is_hovered(state.hovered_point, geom.voice_test_mic_btn),
        palette,
    )?;
    draw_settings_button_hover(
        rt,
        dwrite,
        geom.voice_refresh_mic_btn,
        "Refresh",
        false,
        is_hovered(state.hovered_point, geom.voice_refresh_mic_btn),
        palette,
    )
}

fn draw_settings_models(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let preset = state.settings.provider.preset();

    // Card 1: 8-provider switcher grid (4x2).
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 114.0);
    draw_settings_card(rt, dwrite, c1, "AI Provider (restarts bundled brain)", palette)?;
    let short_names = [
        "OpenAI",
        "Anthropic",
        "Gemini",
        "OpenRouter",
        "DeepSeek",
        "Ollama",
        "ChatGPT Plan",
        "Demo",
    ];
    for (i, (&prov, &label)) in ProviderId::ALL.iter().zip(short_names.iter()).enumerate() {
        let r = geom.models_provider_pills[i];
        let active = state.settings.provider == prov;
        fill_rounded(rt, r, 7.0, if active { palette.canopy } else { palette.surface })?;
        if !active {
            stroke_rounded(rt, r, 7.0, palette.hairline_strong, 0.8)?;
        }
        draw_text(
            rt,
            dwrite,
            label,
            r,
            Typography::CAPTION,
            if active { Color::WHITE } else { palette.ink },
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // Card 2: Editable model name + data recipient + brain endpoint.
    let c2 = Rect::new(p.x, c1.bottom() + 12.0, p.w, 114.0);
    draw_settings_card(
        rt,
        dwrite,
        c2,
        &format!("Model & Endpoint ({})", preset.display_name),
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "Model name",
        Rect::new(c2.x + 14.0, geom.models_name_input.y, 120.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    fill_rounded(rt, geom.models_name_input, 6.0, palette.surface)?;
    stroke_rounded(
        rt,
        geom.models_name_input,
        6.0,
        if state.model_focused {
            palette.canopy
        } else {
            palette.hairline_strong
        },
        if state.model_focused { 1.4 } else { 0.9 },
    )?;
    let model_display = if state.model_focused {
        format!("{}|", state.model_draft)
    } else if state.model_draft.is_empty() {
        state.settings.model.clone()
    } else {
        state.model_draft.clone()
    };
    draw_text(
        rt,
        dwrite,
        &model_display,
        geom.models_name_input.inset(8.0, 0.0),
        Typography::MONO_STRONG,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button(rt, dwrite, geom.models_name_apply_btn, "Apply", false, palette)?;
    draw_text(
        rt,
        dwrite,
        &format!("Data goes to: {}", preset.data_recipient),
        Rect::new(c2.x + 14.0, c2.y + 68.0, c2.w - 28.0, 18.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        &format!("Brain endpoint: {}", state.settings.brain_url),
        Rect::new(c2.x + 14.0, c2.y + 88.0, c2.w - 28.0, 18.0),
        Typography::MONO,
        palette.ink3,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Card 3: Multi-provider Windows Credential Manager input + Save Key.
    let c3 = Rect::new(p.x, c2.bottom() + 12.0, p.w, 120.0);
    draw_settings_card(rt, dwrite, c3, "Windows Credential Manager", palette)?;
    if let Some(cred_key) = provider_cred_key(state.settings.provider) {
        let target = format!("Freefall:{cred_key}");
        draw_text(
            rt,
            dwrite,
            &target,
            Rect::new(c3.x + 14.0, c3.y + 32.0, c3.w - 28.0, 18.0),
            Typography::MONO_STRONG,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            if state.provider_key_saved {
                "Stored securely in Credential Vault ✓ (never written to disk)"
            } else {
                "No API key stored for this provider — paste below and click Save Key"
            },
            Rect::new(c3.x + 14.0, c3.y + 52.0, c3.w - 28.0, 18.0),
            Typography::CAPTION,
            if state.provider_key_saved {
                palette.landed_text
            } else {
                palette.hold
            },
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        fill_rounded(rt, geom.models_key_input, 6.0, palette.surface)?;
        stroke_rounded(
            rt,
            geom.models_key_input,
            6.0,
            if state.key_focused {
                palette.canopy
            } else {
                palette.hairline_strong
            },
            if state.key_focused { 1.4 } else { 0.9 },
        )?;
        let (display, is_placeholder) =
            mask_secret_display(&state.key_draft, state.provider_key_saved, state.key_focused, cred_key);
        draw_text(
            rt,
            dwrite,
            &display,
            geom.models_key_input.inset(8.0, 0.0),
            Typography::CAPTION,
            if is_placeholder { palette.ink3 } else { palette.ink },
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_settings_button(rt, dwrite, geom.models_save_key_btn, "Save Key", true, palette)
    } else {
        draw_text(
            rt,
            dwrite,
            &format!(
                "{} does not require an API key in Credential Manager.",
                preset.display_name
            ),
            Rect::new(c3.x + 14.0, c3.y + 42.0, c3.w - 28.0, 22.0),
            Typography::CALLOUT,
            palette.landed_text,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            "Select OpenAI, Anthropic, Gemini, OpenRouter, or DeepSeek above to manage cloud API keys.",
            Rect::new(c3.x + 14.0, c3.y + 70.0, c3.w - 28.0, 32.0),
            Typography::CAPTION,
            palette.ink2,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            true,
        )
    }
}

fn draw_settings_safety(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 184.0);
    draw_settings_card(rt, dwrite, c1, "Safety & Control", palette)?;
    draw_settings_toggle_row(
        rt,
        dwrite,
        c1,
        geom.safety_drive_toggle,
        "Allow Drive mode (hardware mouse & keyboard)",
        state.settings.drive_consent,
        palette,
    )?;
    draw_settings_toggle_row(
        rt,
        dwrite,
        c1,
        geom.safety_ask_toggle,
        "Ask before sending, deleting, paying",
        state.ask_before_acting,
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "Confirmation countdown",
        Rect::new(c1.x + 14.0, geom.safety_countdown_minus.y, 220.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button(rt, dwrite, geom.safety_countdown_minus, "−", false, palette)?;
    draw_text(
        rt,
        dwrite,
        &format!("{} s", state.settings.confirm_countdown_s),
        Rect::new(
            geom.safety_countdown_minus.right(),
            geom.safety_countdown_minus.y,
            46.0,
            26.0,
        ),
        Typography::MONO_STRONG,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button(rt, dwrite, geom.safety_countdown_plus, "+", false, palette)?;

    draw_text(
        rt,
        dwrite,
        "Pointer tolerance",
        Rect::new(c1.x + 14.0, geom.safety_tolerance_segments[0].y, 180.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let tol_idx = match state.settings.pointer_tolerance {
        PointerTolerance::Standard => 0,
        PointerTolerance::Generous => 1,
        PointerTolerance::Strict => 2,
    };
    draw_segmented_control(
        rt,
        dwrite,
        &geom.safety_tolerance_segments,
        &["Standard", "Generous", "Strict"],
        tol_idx,
        None,
        palette,
    )?;

    // Card 2: Always-on Esc twice kill switch badge.
    let c2 = Rect::new(p.x, c1.bottom() + 12.0, p.w, 96.0);
    draw_settings_card(rt, dwrite, c2, "Emergency Stop", palette)?;
    let badge = Rect::new(c2.x + 14.0, c2.y + 34.0, 168.0, 24.0);
    fill_rounded(rt, badge, 12.0, palette.landed.with_alpha(0.18))?;
    draw_text(
        rt,
        dwrite,
        "Esc twice — Always On",
        badge,
        Typography::CAPTION,
        palette.landed_text,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "Press Esc twice at any time to immediately release input, cancel confirmations, and stop Freefall.",
        Rect::new(c2.x + 14.0, c2.y + 62.0, c2.w - 28.0, 28.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        true,
    )?;

    // Card 3: Security invariants.
    let c3 = Rect::new(p.x, c2.bottom() + 12.0, p.w, 92.0);
    draw_settings_card(rt, dwrite, c3, "Built-in Protection", palette)?;
    draw_text(
        rt,
        dwrite,
        "ConfirmPill enforces a 0.5 s settle window, rejects synthetic SendInput clicks, and never accepts Return. Admin windows are isolated by Windows UIPI.",
        Rect::new(c3.x + 14.0, c3.y + 34.0, c3.w - 28.0, 48.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        true,
    )
}

fn draw_settings_shortcuts(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 174.0);
    draw_settings_card(rt, dwrite, c1, "Global Shortcuts", palette)?;
    let rows = [
        ("Push to talk", state.settings.hotkey_ptt.as_str()),
        ("Command bar", state.settings.hotkey_open.as_str()),
        ("Voice / Text toggle", state.settings.hotkey_voice_toggle.as_str()),
        ("Stop immediately", "Esc × 2"),
    ];
    for (i, (label, key)) in rows.iter().enumerate() {
        let ry = c1.y + 36.0 + i as f32 * 32.0;
        draw_text(
            rt,
            dwrite,
            label,
            Rect::new(c1.x + 14.0, ry, 240.0, 24.0),
            Typography::CALLOUT,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let cap = Rect::new(c1.right() - 144.0, ry, 130.0, 24.0);
        fill_rounded(rt, cap, 6.0, palette.surface)?;
        stroke_rounded(rt, cap, 6.0, palette.hairline_strong, 0.9)?;
        draw_text(
            rt,
            dwrite,
            key,
            cap,
            Typography::MONO_STRONG,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    let c2 = Rect::new(p.x, c1.bottom() + 12.0, p.w, 110.0);
    draw_settings_card(rt, dwrite, c2, "Hotkey Conflict Check", palette)?;
    let has_conflict = state.hotkey_status.to_ascii_lowercase().contains("conflict")
        && !state.hotkey_status.to_ascii_lowercase().contains("no conflict");
    fill_circle(
        rt,
        c2.x + 20.0,
        c2.y + 44.0,
        4.5,
        if has_conflict { palette.hold } else { palette.landed },
    )?;
    draw_text(
        rt,
        dwrite,
        &state.hotkey_status,
        Rect::new(c2.x + 32.0, c2.y + 33.0, c2.w - 46.0, 22.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button(rt, dwrite, geom.shortcuts_check_btn, "Check Conflicts", true, palette)
}

fn draw_settings_privacy(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 232.0);
    draw_settings_card(rt, dwrite, c1, "Capture Scope", palette)?;
    draw_text(
        rt,
        dwrite,
        "Share scope",
        Rect::new(c1.x + 14.0, geom.privacy_scope_segments[0].y, 160.0, 26.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let (scope_idx, selected_app) = match &state.settings.capture_scope {
        CaptureScopeSetting::FullScreen => (0, None),
        CaptureScopeSetting::PrivateApp(app) => (1, Some(app.as_str())),
    };
    draw_segmented_control(
        rt,
        dwrite,
        &geom.privacy_scope_segments,
        &["Whole screen", "Private: one app"],
        scope_idx,
        None,
        palette,
    )?;

    draw_text(
        rt,
        dwrite,
        "Running apps (WindowsTerminal refused in Private mode)",
        Rect::new(c1.x + 14.0, geom.privacy_refresh_apps_btn.y, 360.0, 22.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button(rt, dwrite, geom.privacy_refresh_apps_btn, "Refresh", false, palette)?;

    if state.running_apps.is_empty() {
        draw_text(
            rt,
            dwrite,
            "No eligible windows found — click Refresh to scan running apps.",
            Rect::new(c1.x + 14.0, c1.y + 106.0, c1.w - 28.0, 24.0),
            Typography::CAPTION,
            palette.ink3,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    } else {
        for (i, row_rect) in geom.privacy_app_rows.iter().enumerate() {
            let Some(app) = state.running_apps.get(i) else {
                break;
            };
            let is_sel = selected_app.is_some_and(|s| s.eq_ignore_ascii_case(app));
            fill_rounded(
                rt,
                *row_rect,
                6.0,
                if is_sel { palette.canopy_soft } else { palette.surface },
            )?;
            stroke_rounded(
                rt,
                *row_rect,
                6.0,
                if is_sel { palette.canopy } else { palette.hairline },
                0.8,
            )?;
            let label = if is_sel {
                format!("✓  {app}  (Private mode target)")
            } else {
                app.clone()
            };
            draw_text(
                rt,
                dwrite,
                &label,
                row_rect.inset(10.0, 0.0),
                Typography::CAPTION,
                if is_sel { palette.accent_text } else { palette.ink },
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
        }
    }

    let c2 = Rect::new(p.x, c1.bottom() + 12.0, p.w, 148.0);
    draw_settings_card(rt, dwrite, c2, "Visibility & Memory", palette)?;
    draw_settings_toggle_row(
        rt,
        dwrite,
        c2,
        geom.privacy_see_freefall_toggle,
        "Let model see Freefall (WDA_EXCLUDEFROMCAPTURE)",
        state.settings.let_model_see_freefall,
        palette,
    )?;
    draw_settings_toggle_row(
        rt,
        dwrite,
        c2,
        geom.privacy_remember_toggle,
        "Remember recent tasks",
        state.settings.remember_tasks,
        palette,
    )?;
    draw_text(
        rt,
        dwrite,
        "Clear planner memory sent to the brain",
        Rect::new(c2.x + 14.0, geom.privacy_clear_memory_btn.y, 280.0, 26.0),
        Typography::CAPTION,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_settings_button(
        rt,
        dwrite,
        geom.privacy_clear_memory_btn,
        "Clear Memory",
        false,
        palette,
    )
}

fn draw_settings_about(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    p: Rect,
    geom: &SettingsPaneGeometry,
    state: &SettingsVisualState,
    palette: &Palette,
) -> Result<(), String> {
    let c1 = Rect::new(p.x, p.y + 34.0, p.w, 146.0);
    draw_settings_card(rt, dwrite, c1, "Application", palette)?;
    draw_text(
        rt,
        dwrite,
        &format!("freefall-app {}", env!("CARGO_PKG_VERSION")),
        Rect::new(c1.x + 14.0, c1.y + 34.0, c1.w - 28.0, 24.0),
        Typography::TITLE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "MIT License · Native Direct2D 1.1 · Windows 11 Mica/Acrylic · WASAPI · WGC",
        Rect::new(c1.x + 14.0, c1.y + 64.0, c1.w - 28.0, 20.0),
        Typography::CALLOUT,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    draw_text(
        rt,
        dwrite,
        "Protocol v1 over local loopback · Signed GitHub updates verified with Ed25519 + SHA-256",
        Rect::new(c1.x + 14.0, c1.y + 92.0, c1.w - 28.0, 36.0),
        Typography::CAPTION,
        palette.ink3,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        true,
    )?;

    let c2 = Rect::new(p.x, c1.bottom() + 12.0, p.w, 130.0);
    draw_settings_card(rt, dwrite, c2, "Software Updates", palette)?;
    draw_text(
        rt,
        dwrite,
        &state.update_status,
        Rect::new(c2.x + 14.0, c2.y + 34.0, c2.w - 28.0, 42.0),
        Typography::CALLOUT,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        true,
    )?;
    draw_settings_button(
        rt,
        dwrite,
        geom.about_check_updates_btn,
        "Check for Updates",
        true,
        palette,
    )
}

// ------------------------------------------------------------------ History (`780x520` DIP)

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HistoryVisualState {
    pub search_query: String,
    pub search_focused: bool,
    pub now_epoch_s: i64,
    pub tasks: Vec<TaskRecord>,
    pub selected_index: usize,
}

/// One clickable row in the History window's left task list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryRowHit {
    pub task_index: usize,
    pub rect: Rect,
}

/// Computes the visible grouped task rows in the History left rail (`Today` / `Yesterday` / `Earlier`).
pub fn history_list_rows(
    layout: &HistoryLayout,
    tasks: &[TaskRecord],
    query: &str,
    now_epoch_s: i64,
) -> Vec<(Option<DayGroup>, HistoryRowHit)> {
    let q = query.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let mut y = layout.list_area.y;
    let mut last_group: Option<DayGroup> = None;

    for (idx, rec) in tasks.iter().enumerate() {
        if !q.is_empty() && !rec.title.to_ascii_lowercase().contains(&q) {
            continue;
        }
        let group = DayGroup::classify(rec.started_at_epoch_s, now_epoch_s);
        let header = if last_group != Some(group) {
            last_group = Some(group);
            if y + 20.0 > layout.list_area.bottom() {
                break;
            }
            y += 20.0;
            Some(group)
        } else {
            None
        };
        if y + 36.0 > layout.list_area.bottom() {
            break;
        }
        let rect = Rect::new(layout.list_area.x, y, layout.list_area.w, 34.0);
        out.push((header, HistoryRowHit { task_index: idx, rect }));
        y = rect.bottom() + 4.0;
    }
    out
}

/// Close button rectangle in the top-right corner of the History detail pane.
pub fn history_close_btn_rect(layout: &HistoryLayout) -> Rect {
    Rect::new(layout.detail_pane.right() - 20.0 - 64.0, 16.0, 64.0, 26.0)
}

/// Renders the `780 x 520` DIP History window with day-grouped task list, 6-clock stacked horizontal bar
/// (`See`/`Send`/`Think`/`Act`/`App`/`Check`), per-step breakdown, `Replay in Dry-run`, and `Copy log`.
pub fn draw_history(
    rt: &ID2D1RenderTarget,
    dwrite: &IDWriteFactory,
    layout: &HistoryLayout,
    state: &HistoryVisualState,
    palette: &Palette,
) -> Result<(), String> {
    fill_rounded(rt, layout.window, 0.0, palette.surface)?;
    fill_rounded(rt, layout.list_rail, 0.0, palette.surface_sunken)?;
    fill_rounded(
        rt,
        Rect::new(layout.list_rail.right(), 0.0, 1.0, layout.window.h),
        0.0,
        palette.hairline,
    )?;

    // Search box in left rail.
    fill_rounded(rt, layout.search_box, 7.0, palette.surface)?;
    stroke_rounded(
        rt,
        layout.search_box,
        7.0,
        if state.search_focused {
            palette.canopy
        } else {
            palette.hairline_strong
        },
        if state.search_focused { 1.3 } else { 0.8 },
    )?;
    let (search_text, search_col) = if state.search_query.is_empty() {
        (
            if state.search_focused {
                "Search tasks…|"
            } else {
                "Search tasks…"
            },
            palette.ink3,
        )
    } else {
        (state.search_query.as_str(), palette.ink)
    };
    draw_text(
        rt,
        dwrite,
        search_text,
        layout.search_box.inset(10.0, 0.0),
        Typography::CAPTION,
        search_col,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Left rail grouped task list (`Today` / `Yesterday` / `Earlier`).
    let rows = history_list_rows(layout, &state.tasks, &state.search_query, state.now_epoch_s);
    if rows.is_empty() {
        draw_text(
            rt,
            dwrite,
            "No tasks recorded yet.",
            Rect::new(
                layout.list_area.x + 8.0,
                layout.list_area.y + 12.0,
                layout.list_area.w - 16.0,
                24.0,
            ),
            Typography::CAPTION,
            palette.ink3,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    } else {
        for (header, hit) in &rows {
            if let Some(group) = header {
                let g_label = match group {
                    DayGroup::Today => "TODAY",
                    DayGroup::Yesterday => "YESTERDAY",
                    DayGroup::Earlier => "EARLIER",
                };
                draw_text(
                    rt,
                    dwrite,
                    g_label,
                    Rect::new(hit.rect.x + 8.0, hit.rect.y - 18.0, hit.rect.w - 16.0, 16.0),
                    Typography::CAPTION,
                    palette.ink3,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                    DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                    false,
                )?;
            }
            let rec = &state.tasks[hit.task_index];
            let selected = hit.task_index == state.selected_index;
            if selected {
                fill_rounded(rt, hit.rect, 7.0, palette.canopy_soft)?;
                fill_rounded(
                    rt,
                    Rect::new(hit.rect.x, hit.rect.y + 7.0, 3.0, hit.rect.h - 14.0),
                    1.5,
                    palette.canopy,
                )?;
            }
            let dot_col = match rec.status {
                TaskStatus::Done => palette.landed,
                TaskStatus::Running => palette.canopy,
                TaskStatus::Failed => palette.cutaway,
                TaskStatus::Stopped => palette.hold,
            };
            fill_circle(rt, hit.rect.x + 14.0, hit.rect.y + hit.rect.h * 0.5, 3.5, dot_col)?;
            draw_text(
                rt,
                dwrite,
                &rec.title,
                Rect::new(hit.rect.x + 24.0, hit.rect.y, hit.rect.w - 64.0, hit.rect.h),
                Typography::CAPTION,
                if selected { palette.accent_text } else { palette.ink },
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            draw_text(
                rt,
                dwrite,
                &format!("{:.1}s", rec.duration_s),
                Rect::new(hit.rect.right() - 40.0, hit.rect.y, 34.0, hit.rect.h),
                Typography::MONO,
                palette.ink3,
                DWRITE_TEXT_ALIGNMENT_TRAILING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
        }
    }

    // Right detail pane header + Close button.
    let dp = layout.detail_pane;
    let pad = 20.0;
    let close_btn = history_close_btn_rect(layout);
    draw_settings_button(rt, dwrite, close_btn, "Close", false, palette)?;

    let Some(task) = state.tasks.get(state.selected_index) else {
        draw_text(
            rt,
            dwrite,
            "Task History",
            Rect::new(dp.x + pad, 16.0, dp.w - 110.0, 26.0),
            Typography::TITLE,
            palette.ink,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        draw_text(
            rt,
            dwrite,
            "Ask Freefall from the Command Bar or Popover to see 6-clock timing breakdowns here.",
            Rect::new(dp.x + pad, 64.0, dp.w - 2.0 * pad, 44.0),
            Typography::CALLOUT,
            palette.ink2,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            true,
        )?;
        return Ok(());
    };

    draw_text(
        rt,
        dwrite,
        &task.title,
        Rect::new(dp.x + pad, 16.0, dp.w - 110.0, 26.0),
        Typography::TITLE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // Mode pill + status + total duration.
    let mode_pill = Rect::new(dp.x + pad, 50.0, 82.0, 22.0);
    fill_rounded(rt, mode_pill, 11.0, palette.canopy_soft)?;
    draw_text(
        rt,
        dwrite,
        mode_display_name(task.mode),
        mode_pill,
        Typography::CAPTION,
        palette.accent_text,
        DWRITE_TEXT_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;
    let status_label = match task.status {
        TaskStatus::Running => "Running",
        TaskStatus::Done => "Completed",
        TaskStatus::Failed => "Failed",
        TaskStatus::Stopped => "Stopped",
    };
    draw_text(
        rt,
        dwrite,
        &format!(
            "{status_label} · {:.2}s total · {} step(s)",
            task.duration_s,
            task.steps.len()
        ),
        Rect::new(mode_pill.right() + 10.0, 50.0, dp.w - 132.0, 22.0),
        Typography::CALLOUT,
        palette.ink2,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    // 6-Clock Stacked Horizontal Bar (`See` | `Send` | `Think` | `Act` | `App` | `Check`).
    draw_text(
        rt,
        dwrite,
        "6-Clock Latency Breakdown",
        Rect::new(dp.x + pad, 92.0, dp.w - 2.0 * pad, 20.0),
        Typography::HEADLINE,
        palette.ink,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        false,
    )?;

    let clock_colors = [
        palette.sky,         // See
        palette.canopy_hi,   // Send
        palette.canopy,      // Think
        palette.landed,      // Act
        palette.hold,        // App
        palette.accent_text, // Check
    ];
    let clock_names = ["See", "Send", "Think", "Act", "App", "Check"];
    let clock_ms = [
        task.clocks.see_ms,
        task.clocks.send_ms,
        task.clocks.think_ms,
        task.clocks.act_ms,
        task.clocks.app_ms,
        task.clocks.check_ms,
    ];

    fill_rounded(rt, layout.clock_bar, 6.0, palette.surface_sunken)?;
    for (i, &seg) in layout.clock_segments.iter().enumerate() {
        if seg.w > 0.5 {
            fill_rounded(rt, seg, 3.0, clock_colors[i])?;
        }
    }
    stroke_rounded(rt, layout.clock_bar, 6.0, palette.hairline, 0.8)?;

    // Legend row beneath clock bar.
    let leg_w = layout.clock_bar.w / 6.0;
    let leg_y = layout.clock_bar.bottom() + 8.0;
    for i in 0..6 {
        let lx = layout.clock_bar.x + i as f32 * leg_w;
        fill_circle(rt, lx + 4.0, leg_y + 8.0, 3.5, clock_colors[i])?;
        draw_text(
            rt,
            dwrite,
            &format!("{} {}ms", clock_names[i], clock_ms[i]),
            Rect::new(lx + 11.0, leg_y, leg_w - 12.0, 16.0),
            Typography::CAPTION,
            palette.ink2,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    }

    // Per-step timeline with mini 6-clock stacked bars.
    let steps_top = leg_y + 28.0;
    let steps_bottom = layout.replay_btn.y - 14.0;
    let steps_card = Rect::new(
        dp.x + pad,
        steps_top,
        dp.w - 2.0 * pad,
        (steps_bottom - steps_top).max(60.0),
    );
    draw_settings_card(rt, dwrite, steps_card, "Steps", palette)?;

    if task.steps.is_empty() {
        draw_text(
            rt,
            dwrite,
            "No step details recorded for this task.",
            Rect::new(steps_card.x + 14.0, steps_card.y + 36.0, steps_card.w - 28.0, 22.0),
            Typography::CAPTION,
            palette.ink3,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
    } else {
        let mut sy = steps_card.y + 34.0;
        for step in &task.steps {
            if sy + 36.0 > steps_card.bottom() - 8.0 {
                break;
            }
            let dot_col = match step.status {
                StepStatus::Done => palette.landed,
                StepStatus::Active => palette.canopy,
                StepStatus::Waiting => palette.hold,
                StepStatus::Failed => palette.cutaway,
                StepStatus::Todo => palette.ink3,
            };
            fill_circle(rt, steps_card.x + 20.0, sy + 9.0, 3.5, dot_col)?;
            draw_text(
                rt,
                dwrite,
                &step.label,
                Rect::new(steps_card.x + 32.0, sy, steps_card.w - 104.0, 18.0),
                Typography::CALLOUT,
                palette.ink,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            draw_text(
                rt,
                dwrite,
                &format!("{} ms", step.duration_ms),
                Rect::new(steps_card.right() - 72.0, sy, 58.0, 18.0),
                Typography::MONO,
                palette.ink2,
                DWRITE_TEXT_ALIGNMENT_TRAILING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;

            // Mini 6-clock bar for this step.
            let mini_bar = Rect::new(steps_card.x + 32.0, sy + 21.0, steps_card.w - 46.0, 6.0);
            fill_rounded(rt, mini_bar, 3.0, palette.surface)?;
            let fracs = step.clocks.fractions();
            let mut mx = mini_bar.x;
            for (ci, &frac) in fracs.iter().enumerate() {
                let sw = (frac.clamp(0.0, 1.0) * mini_bar.w).min(mini_bar.right() - mx);
                if sw > 0.5 {
                    fill_rounded(rt, Rect::new(mx, mini_bar.y, sw, mini_bar.h), 2.0, clock_colors[ci])?;
                    mx += sw;
                }
            }
            sy += 36.0;
        }
    }

    // Bottom action buttons (`Replay in Dry-run`, `Copy log`).
    draw_settings_button(rt, dwrite, layout.replay_btn, "Replay in Dry-run", true, palette)?;
    draw_settings_button(rt, dwrite, layout.copy_btn, "Copy log", false, palette)
}

pub fn mode_display_name(mode: Mode) -> &'static str {
    match mode {
        Mode::DryRun => "Dry-run",
        Mode::Background => "Background",
        Mode::Drive => "Drive",
        Mode::Guide => "Guide",
    }
}

fn mode_description(mode: Mode) -> &'static str {
    match mode {
        Mode::DryRun => "Plans actions without clicking or typing.",
        Mode::Background => "Acts via UI Automation without moving your cursor.",
        Mode::Drive => "Controls mouse and keyboard directly (Esc twice stops).",
        Mode::Guide => "Highlights and draws on-screen instructions for you.",
    }
}
