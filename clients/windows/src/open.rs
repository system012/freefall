//! Native Windows `open` target parsing, URL/mailto/domain validation, and
//! Private-mode enforcement. Pure and OS-neutral so every security rule is
//! unit-tested on any OS; `win::open` executes the resolved [`OpenTarget`]
//! via `ShellExecuteW`.

use std::path::Path;

pub const MAX_OPEN_LEN: usize = 200;

/// What `open "..."` resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Folder(String),
    App(AppTarget),
    Url(String),
    Mailto(String),
}

/// A launchable Windows application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppTarget {
    /// Executable or Start Menu shortcut path.
    Path(String),
    /// Microsoft Store / MSIX App User Model ID, launched via `shell:AppsFolder\<aumid>`.
    StoreApp(String),
}

impl AppTarget {
    /// Argument passed to `ShellExecuteW(..., "open", ...)`.
    pub fn shell_target(&self) -> String {
        match self {
            AppTarget::Path(p) => p.clone(),
            AppTarget::StoreApp(aumid) => format!(r"shell:AppsFolder\{aumid}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    Scheme,
    Invalid,
}

impl LinkError {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkError::Scheme => "open_scheme_refused",
            LinkError::Invalid => "open_invalid_url",
        }
    }
}

/// Real TLDs accepted when normalizing a bare domain like `example.com` into `https://example.com`.
const KNOWN_TLDS: &[&str] = &[
    "com", "org", "net", "edu", "gov", "mil", "int", "io", "co", "ai", "dev", "app", "me", "info", "biz", "xyz", "gg",
    "tv", "fm", "am", "cc", "sh", "so", "to", "ly", "rs", "pro", "cloud", "tech", "site", "online", "store", "page",
    "news", "wiki", "docs", "uk", "de", "fr", "it", "es", "nl", "ch", "at", "be", "se", "no", "dk", "fi", "pl", "pt",
    "ie", "ca", "au", "nz", "jp", "kr", "cn", "in", "br", "mx", "eu", "us", "cz", "gr", "hu", "ro", "sk", "bg", "hr",
    "si", "lt", "lv", "ee", "is", "lu", "mt", "cy", "tr", "il", "ae", "sa", "za", "sg", "hk", "tw", "ar", "cl", "pe",
    "ua",
];

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn has_scheme_prefix(text: &str) -> Option<&str> {
    if is_windows_drive_path(text) {
        return None;
    }
    let colon = text.find(':')?;
    let scheme = &text[..colon];
    if scheme.is_empty()
        || !scheme.as_bytes()[0].is_ascii_alphabetic()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return None;
    }
    Some(scheme)
}

fn validate_http_url(text: &str, scheme: &str) -> Result<String, LinkError> {
    let rest = text
        .get(scheme.len()..)
        .and_then(|s| s.strip_prefix("://"))
        .ok_or(LinkError::Invalid)?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() || authority.contains('@') || authority.contains('%') {
        return Err(LinkError::Invalid);
    }
    let (host, port_str) = if authority.starts_with('[') {
        let close = authority.find(']').ok_or(LinkError::Invalid)?;
        let h = &authority[..=close];
        let tail = &authority[close + 1..];
        if tail.is_empty() {
            (h, None)
        } else if let Some(p) = tail.strip_prefix(':') {
            (h, Some(p))
        } else {
            return Err(LinkError::Invalid);
        }
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, Some(p))
    } else {
        (authority, None)
    };
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err(LinkError::Invalid);
    }
    if let Some(p) = port_str {
        let port = p.parse::<u16>().map_err(|_| LinkError::Invalid)?;
        if port == 0 {
            return Err(LinkError::Invalid);
        }
    }
    Ok(text.to_string())
}

fn validate_mailto(text: &str) -> Result<String, LinkError> {
    let rest = &text["mailto:".len()..];
    if rest.starts_with("//") || rest.contains('#') {
        return Err(LinkError::Invalid);
    }
    let (addr, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let (local, domain) = addr.split_once('@').ok_or(LinkError::Invalid)?;
    if local.is_empty()
        || local.contains(['@', '/', ':', ',', ';', '?', '&', '%'])
        || local.chars().any(char::is_whitespace)
    {
        return Err(LinkError::Invalid);
    }
    if domain.is_empty()
        || !domain.contains('.')
        || !domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(LinkError::Invalid);
    }
    if let Some(q) = query {
        if q.is_empty() {
            return Err(LinkError::Invalid);
        }
        for pair in q.split('&') {
            let (k, _v) = pair.split_once('=').ok_or(LinkError::Invalid)?;
            let key = k.to_ascii_lowercase();
            if key != "subject" && key != "body" {
                return Err(LinkError::Invalid);
            }
        }
    }
    Ok(text.to_string())
}

fn is_bare_domain(text: &str) -> bool {
    if text.is_empty()
        || text.len() > MAX_OPEN_LEN
        || text.chars().any(char::is_whitespace)
        || text.contains(['\\', ':', '@', '%'])
        || text.starts_with(['/', '~', '.'])
    {
        return false;
    }
    let host_end = text.find(['/', '?', '#']).unwrap_or(text.len());
    let host = &text[..host_end];
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    if labels.iter().any(|l| {
        l.is_empty()
            || l.starts_with('-')
            || l.ends_with('-')
            || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return false;
    }
    let tld = labels.last().unwrap().to_ascii_lowercase();
    KNOWN_TLDS.contains(&tld.as_str())
}

/// Parse an `http://`, `https://`, `mailto:`, or bare-domain link.
/// A refused scheme returns `Err(LinkError::Scheme)` and never falls through
/// to application lookup.
pub fn parse_link(raw: &str) -> Result<Option<OpenTarget>, LinkError> {
    let text = raw.trim();
    if let Some(scheme_raw) = has_scheme_prefix(text) {
        let scheme = scheme_raw.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https" | "mailto") {
            return Err(LinkError::Scheme);
        }
        if text.chars().count() > MAX_OPEN_LEN
            || text.contains('\\')
            || text.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(LinkError::Invalid);
        }
        let decoded = percent_decode(text).ok_or(LinkError::Invalid)?;
        if decoded.chars().any(char::is_control) {
            return Err(LinkError::Invalid);
        }
        if scheme == "mailto" {
            return validate_mailto(text).map(|m| Some(OpenTarget::Mailto(m)));
        }
        return validate_http_url(text, scheme_raw).map(|u| Some(OpenTarget::Url(u)));
    }
    if is_bare_domain(text) {
        let normalized = format!("https://{text}");
        if normalized.chars().count() > MAX_OPEN_LEN {
            return Err(LinkError::Invalid);
        }
        let decoded = percent_decode(&normalized).ok_or(LinkError::Invalid)?;
        if decoded.chars().any(char::is_control) {
            return Err(LinkError::Invalid);
        }
        return validate_http_url(&normalized, "https").map(|u| Some(OpenTarget::Url(u)));
    }
    Ok(None)
}

/// Spoken folder names -> subdirectory under `%USERPROFILE%` (empty = home itself).
pub fn known_folder_subpath(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "home" | "home folder" => Some(""),
        "desktop" => Some("Desktop"),
        "documents" => Some("Documents"),
        "downloads" => Some("Downloads"),
        "pictures" => Some("Pictures"),
        "music" => Some("Music"),
        "movies" | "videos" => Some("Videos"),
        _ => None,
    }
}

/// Normalize an app name for Private-mode comparison (`Notepad` == `notepad.exe`).
pub fn normalize_app_name(name: &str) -> String {
    name.trim().to_ascii_lowercase().trim_end_matches(".exe").to_string()
}

/// Private mode allows opening ONLY the bound target app (never folders, URLs,
/// `mailto:`, or other applications).
pub fn check_private(target: &OpenTarget, raw: &str, private_app: Option<&str>) -> Result<(), String> {
    let Some(bound) = private_app else {
        return Ok(());
    };
    match target {
        OpenTarget::App(_) if normalize_app_name(raw) == normalize_app_name(bound) => Ok(()),
        _ => Err("off_target_app".into()),
    }
}

/// Resolve an `open "..."` target purely with injected filesystem and app lookups.
pub fn resolve(
    raw: &str,
    home: &str,
    private_app: Option<&str>,
    is_folder: &dyn Fn(&str) -> bool,
    find_app: &dyn Fn(&str) -> Option<AppTarget>,
) -> Result<OpenTarget, String> {
    let n = raw.trim();
    if n.is_empty() || n.chars().any(|c| c == '\0' || c.is_control()) || n.chars().count() > MAX_OPEN_LEN {
        return Err("bad_command: invalid open target".into());
    }
    match parse_link(n) {
        Ok(Some(link)) => {
            check_private(&link, n, private_app)?;
            return Ok(link);
        }
        Err(e) => return Err(e.as_str().into()),
        Ok(None) => {}
    }

    // Explicit folder path (~, ~/..., C:\...)
    if n == "~" || n.starts_with("~/") || n.starts_with("~\\") || is_windows_drive_path(n) {
        let expanded = if n == "~" {
            home.to_string()
        } else if let Some(rest) = n.strip_prefix("~/").or_else(|| n.strip_prefix("~\\")) {
            join_win(home, rest)
        } else {
            n.to_string()
        };
        if !is_folder(&expanded) {
            return Err("open_not_found".into());
        }
        let target = OpenTarget::Folder(expanded);
        check_private(&target, n, private_app)?;
        return Ok(target);
    }

    // Known user folders (Downloads, Desktop, Documents, ...)
    if let Some(sub) = known_folder_subpath(n) {
        let path = if sub.is_empty() {
            home.to_string()
        } else {
            join_win(home, sub)
        };
        if is_folder(&path) {
            let target = OpenTarget::Folder(path);
            check_private(&target, n, private_app)?;
            return Ok(target);
        }
    }

    // Application lookup (App Paths, Start Menu, Store apps)
    if n.contains(['/', '\\']) {
        return Err("open_not_found".into());
    }
    if let Some(app) = find_app(n) {
        let target = OpenTarget::App(app);
        check_private(&target, n, private_app)?;
        return Ok(target);
    }
    Err("open_not_found".into())
}

fn join_win(base: &str, sub: &str) -> String {
    let sep = if base.contains('\\') { '\\' } else { '/' };
    let base = base.trim_end_matches(['\\', '/']);
    let sub = sub.trim_start_matches(['\\', '/']);
    if sub.is_empty() {
        base.to_string()
    } else {
        format!("{base}{sep}{sub}")
    }
}

/// Match a Start Menu shortcut filename (e.g. `Visual Studio Code.lnk`) against a requested name.
pub fn matches_shortcut_name(file_name: &str, query: &str) -> bool {
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let want = normalize_app_name(query);
    stem.to_ascii_lowercase() == want
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_https_http_bare_domains_and_refuses_bad_schemes() {
        assert_eq!(
            parse_link("https://example.com/path?a=1").unwrap(),
            Some(OpenTarget::Url("https://example.com/path?a=1".into()))
        );
        assert_eq!(
            parse_link("http://localhost:8080/test").unwrap(),
            Some(OpenTarget::Url("http://localhost:8080/test".into()))
        );
        assert_eq!(
            parse_link("docs.rust-lang.org/book").unwrap(),
            Some(OpenTarget::Url("https://docs.rust-lang.org/book".into()))
        );
        assert_eq!(parse_link("notepad.exe").unwrap(), None, ".exe is not a TLD");
        assert_eq!(parse_link("Notepad").unwrap(), None);

        for refused in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/cmd.exe",
            "data:text/html,<h1>hi</h1>",
            "ms-msdt:/id",
            "search-ms:query=foo",
            "vbscript:msgbox(1)",
        ] {
            assert_eq!(parse_link(refused), Err(LinkError::Scheme), "{refused}");
        }
        for invalid in [
            "https://user:pass@example.com",
            "https://example.com:0",
            "https://example.com:99999",
            "https://exam%20ple.com",
            "https://example.com/%0d%0aSet-Cookie:x",
            "https://example.com\\evil",
        ] {
            assert_eq!(parse_link(invalid), Err(LinkError::Invalid), "{invalid}");
        }
    }

    #[test]
    fn validates_mailto_subject_and_body_only() {
        assert_eq!(
            parse_link("mailto:alice@example.com?subject=Hi&body=Hello%20there").unwrap(),
            Some(OpenTarget::Mailto(
                "mailto:alice@example.com?subject=Hi&body=Hello%20there".into()
            ))
        );
        assert_eq!(
            parse_link("mailto:bob@example.org").unwrap(),
            Some(OpenTarget::Mailto("mailto:bob@example.org".into()))
        );
        for bad in [
            "mailto:alice@example.com?attach=C:/secret.txt",
            "mailto:alice@example.com?cc=evil@example.com",
            "mailto:alice@example.com?subject",
            "mailto://alice@example.com",
            "mailto:alice@example.com#frag",
            "mailto:notanemail",
        ] {
            assert_eq!(parse_link(bad), Err(LinkError::Invalid), "{bad}");
        }
    }

    #[test]
    fn resolves_folders_apps_and_enforces_private_mode() {
        let home = r"C:\Users\runneradmin";
        let is_folder = |p: &str| p == r"C:\Users\runneradmin\Downloads" || p == r"C:\Users\runneradmin\Desktop";
        let find_app = |name: &str| match normalize_app_name(name).as_str() {
            "notepad" => Some(AppTarget::Path(r"C:\Windows\notepad.exe".into())),
            "calculator" => Some(AppTarget::StoreApp(
                "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
            )),
            _ => None,
        };

        assert_eq!(
            resolve("Downloads", home, None, &is_folder, &find_app).unwrap(),
            OpenTarget::Folder(r"C:\Users\runneradmin\Downloads".into())
        );
        assert_eq!(
            resolve(r"~\Desktop", home, None, &is_folder, &find_app).unwrap(),
            OpenTarget::Folder(r"C:\Users\runneradmin\Desktop".into())
        );
        assert_eq!(
            resolve("Notepad", home, None, &is_folder, &find_app).unwrap(),
            OpenTarget::App(AppTarget::Path(r"C:\Windows\notepad.exe".into()))
        );
        let calc = resolve("Calculator", home, None, &is_folder, &find_app).unwrap();
        assert_eq!(
            calc,
            OpenTarget::App(AppTarget::StoreApp(
                "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()
            ))
        );
        if let OpenTarget::App(a) = calc {
            assert_eq!(
                a.shell_target(),
                r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
            );
        }

        // Private mode: allows only the bound app; refuses other apps, folders, URLs, mailto.
        assert!(resolve("notepad.exe", home, Some("Notepad"), &is_folder, &find_app).is_ok());
        assert_eq!(
            resolve("Calculator", home, Some("Notepad"), &is_folder, &find_app).unwrap_err(),
            "off_target_app"
        );
        assert_eq!(
            resolve("Downloads", home, Some("Notepad"), &is_folder, &find_app).unwrap_err(),
            "off_target_app"
        );
        assert_eq!(
            resolve("https://example.com", home, Some("Notepad"), &is_folder, &find_app).unwrap_err(),
            "off_target_app"
        );
        assert_eq!(
            resolve("mailto:a@example.com", home, Some("Notepad"), &is_folder, &find_app).unwrap_err(),
            "off_target_app"
        );
    }

    #[test]
    fn matches_start_menu_shortcuts() {
        assert!(matches_shortcut_name("Notepad.lnk", "notepad"));
        assert!(matches_shortcut_name("Visual Studio Code.lnk", "visual studio code"));
        assert!(!matches_shortcut_name("WordPad.lnk", "Word"));
    }
}
