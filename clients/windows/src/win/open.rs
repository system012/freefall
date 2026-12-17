//! Native Windows `open` launcher: App Paths registry lookup, Start Menu
//! shortcut scan, Store app (`shell:AppsFolder\...`) resolution, and
//! `ShellExecuteW` execution.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use freefall_client_core::backend::SystemOpen;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::open::{self, AppTarget, OpenTarget};

/// Native Windows launcher implementing [`SystemOpen`].
#[derive(Debug, Default)]
pub struct WinOpener;

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn read_reg_sz(root: HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    let subkey_w = wide(subkey);
    let value_w = value_name.map(wide);
    let mut size: u32 = 0;
    // SAFETY: query buffer size first with valid null-terminated UTF-16 strings.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            value_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: buffer is sized to `size` bytes as reported by RegGetValueW.
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            value_w.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let len = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..len])
        .trim()
        .trim_matches('"')
        .to_string();
    (!s.is_empty()).then_some(s)
}

fn find_app_path(name: &str) -> Option<AppTarget> {
    let exe = if name.to_ascii_lowercase().ends_with(".exe") {
        name.to_string()
    } else {
        format!("{name}.exe")
    };
    let subkey = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        if let Some(path) = read_reg_sz(root, &subkey, None)
            && Path::new(&path).is_file()
        {
            return Some(AppTarget::Path(path));
        }
    }
    None
}

fn scan_shortcuts_in(dir: &Path, query: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(hit) = scan_shortcuts_in(&path, query, depth - 1) {
                return Some(hit);
            }
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
            && let Some(fname) = path.file_name().and_then(|s| s.to_str())
            && open::matches_shortcut_name(fname, query)
        {
            return Some(path);
        }
    }
    None
}

fn find_start_menu_shortcut(query: &str) -> Option<AppTarget> {
    let mut dirs = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Ok(programdata) = std::env::var("ProgramData") {
        dirs.push(PathBuf::from(programdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    for dir in dirs {
        if let Some(hit) = scan_shortcuts_in(&dir, query, 4) {
            return Some(AppTarget::Path(hit.to_string_lossy().into_owned()));
        }
    }
    None
}

fn find_in_path_or_store(query: &str) -> Option<AppTarget> {
    if let Some(aumid) = query.strip_prefix("shell:AppsFolder\\")
        && !aumid.is_empty()
        && !aumid.chars().any(char::is_control)
    {
        return Some(AppTarget::StoreApp(aumid.to_string()));
    }
    let exe = if query.to_ascii_lowercase().ends_with(".exe") {
        query.to_string()
    } else {
        format!("{query}.exe")
    };
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(&exe);
            if cand.is_file() {
                return Some(AppTarget::Path(cand.to_string_lossy().into_owned()));
            }
        }
    }
    None
}

fn extract_command_exe(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let exe = rest[..end].trim();
        (!exe.is_empty()).then(|| exe.to_string())
    } else {
        let exe = trimmed.split_whitespace().next()?;
        (!exe.is_empty()).then(|| exe.to_string())
    }
}

fn find_default_browser() -> Option<AppTarget> {
    if let Some(prog_id) = read_reg_sz(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice",
        Some("ProgId"),
    ) {
        let cmd_key = format!(r"{prog_id}\shell\open\command");
        if let Some(cmd) = read_reg_sz(HKEY_CLASSES_ROOT, &cmd_key, None)
            && let Some(exe) = extract_command_exe(&cmd)
            && Path::new(&exe).is_file()
        {
            return Some(AppTarget::Path(exe));
        }
    }
    find_app_path("chrome")
        .or_else(|| find_app_path("msedge"))
        .or_else(|| find_app_path("firefox"))
}

fn find_windows_app(name: &str) -> Option<AppTarget> {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "browser" | "web browser" | "default browser") {
        return find_default_browser();
    }
    find_app_path(name)
        .or_else(|| find_start_menu_shortcut(name))
        .or_else(|| find_in_path_or_store(name))
}

fn shell_execute_open(target: &str) -> Result<(), String> {
    let verb = wide("open");
    let file = wide(target);
    // SAFETY: valid null-terminated UTF-16 strings; ShellExecuteW returns > 32 on success.
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        return Err(format!("open failed (ShellExecuteW {})", res.0 as isize));
    }
    Ok(())
}

impl SystemOpen for WinOpener {
    fn open(&mut self, target: &str, private_app: Option<&str>) -> Result<&'static str, String> {
        let home = std::env::var("USERPROFILE").unwrap_or_default();
        let resolved = open::resolve(
            target,
            &home,
            private_app,
            &|p| Path::new(p).is_dir(),
            &find_windows_app,
        )?;
        let launch = match &resolved {
            OpenTarget::Folder(p) | OpenTarget::Url(p) | OpenTarget::Mailto(p) => p.clone(),
            OpenTarget::App(app) => app.shell_target(),
        };
        shell_execute_open(&launch)?;
        Ok("open")
    }
}
