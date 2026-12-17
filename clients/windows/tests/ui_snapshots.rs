//! Windows Direct2D offscreen UI snapshot & native HWND verification tests.
//!
//! Runs on `windows-latest` CI with zero GPU required (`IWICBitmapRenderTarget`).
//! If `FREEFALL_UI_SHOTS_DIR` is set, writes all PNGs there for artifact upload;
//! otherwise writes to a temporary directory.

#![cfg(windows)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use freefall_windows::ui::ThemeConfig;
use freefall_windows::win;
use freefall_windows::win::overlay_win::OverlayPanel;
use freefall_windows::win::shell_win::CommandBarWindow;

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn decode_png_ihdr_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + 4-byte length + 4-byte "IHDR" + 4-byte width + 4-byte height.
    if bytes.len() < 24 || bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

#[test]
fn renders_all_direct2d_ui_snapshots_and_verifies_themes_and_hwnds() {
    win::init().expect("win::init");

    let out_dir = match std::env::var_os("FREEFALL_UI_SHOTS_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir().join(format!("freefall_ui_shots_{}", std::process::id())),
    };

    let reports = win::shots::render_all_shots(&out_dir).expect("render_all_shots");
    assert_eq!(reports.len(), 28, "expected 16 UI shots + 12 flight frames");

    let mut by_name = HashMap::new();
    for r in &reports {
        let bytes = fs::read(&r.path).unwrap_or_else(|e| panic!("read {}: {e}", r.path.display()));
        assert!(bytes.starts_with(&PNG_SIG), "{} missing PNG signature", r.name);
        let (w, h) = decode_png_ihdr_dimensions(&bytes).expect("valid PNG IHDR");
        assert!(w > 0 && h > 0, "{} has zero dimensions", r.name);
        assert_eq!((w, h), (r.width, r.height));
        assert!(
            r.pixel_variance > 1e-4,
            "{} appears blank/solid (variance={})",
            r.name,
            r.pixel_variance
        );
        by_name.insert(r.name.as_str(), r);
    }

    assert!(by_name.contains_key("history_dark.png"), "missing history_dark.png");
    assert!(
        by_name.contains_key("settings_models_dark.png"),
        "missing settings_models_dark.png"
    );
    assert!(
        by_name.contains_key("settings_voice_dark.png"),
        "missing settings_voice_dark.png"
    );
    let hidpi = by_name
        .get("settings_hidpi_200_dark.png")
        .expect("missing settings_hidpi_200_dark.png");
    assert_eq!(
        (hidpi.width, hidpi.height),
        (1400, 1040),
        "settings_hidpi_200_dark.png must be 2x (1400x1040) of 700x520 DIPs"
    );

    // Light theme mean luminance must exceed Dark theme mean luminance for every paired shot.
    for (light_name, dark_name) in [
        ("buddy_states_light.png", "buddy_states_dark.png"),
        ("command_bar_light.png", "command_bar_dark.png"),
        ("popover_light.png", "popover_dark.png"),
        ("confirm_pill_light.png", "confirm_pill_dark.png"),
    ] {
        let light = by_name[light_name];
        let dark = by_name[dark_name];
        assert!(
            light.mean_luminance > dark.mean_luminance,
            "expected {light_name} ({:.3}) > {dark_name} ({:.3})",
            light.mean_luminance,
            dark.mean_luminance
        );
    }

    // Verify real Win32 OverlayPanel & CommandBarWindow HWND creation + WDA_EXCLUDEFROMCAPTURE.
    let overlay = OverlayPanel::create(None, false).expect("OverlayPanel::create");
    assert!(!overlay.hwnd().0.is_null(), "OverlayPanel HWND must be non-null");
    assert!(
        overlay.is_excluded_from_capture(),
        "OverlayPanel must default to WDA_EXCLUDEFROMCAPTURE when let_model_see_freefall=false"
    );

    let cmd_bar = CommandBarWindow::create(None, ThemeConfig::default()).expect("CommandBarWindow::create");
    assert!(!cmd_bar.hwnd().0.is_null(), "CommandBarWindow HWND must be non-null");
}
