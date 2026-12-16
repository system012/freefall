//! Windows auto-updater core: semver comparison, signed manifest parsing,
//! Ed25519 signature verification interface, brain `update check|download --json`
//! parsing, pure-Rust SHA-256 MSI verification, and update health/rollback state.
//!
//! Mirrors `app/Sources/FreefallCore/{UpdateCheck.swift, UpdateInstall.swift}`
//! and `src/freefall/update.py`. Pure and OS-neutral so every security check is
//! unit-tested on Linux and Windows without extra external crates.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use freefall_client_core::serde_json::{self, Value};

pub const WINDOWS_PLATFORM: &str = "windows-x64";
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const FAILURES_BEFORE_ROLLBACK: u32 = 2;
pub const UNREADABLE_ANSWER: &str = "Freefall could not read the update check's answer. Try again later.";
pub const STOP_TASK_FIRST: &str = "Stop the current task first. Freefall restarts to install the update.";

pub const GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

// ------------------------------------------------------------------ Versions

/// Strict `MAJOR.MINOR.PATCH` version (no `"v"` prefix, no leading zeros except
/// `"0"`, at most 6 ASCII digits per component).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.trim().split('.').collect();
        if parts.len() != 3 {
            return None;
        }
        let mut nums = [0u32; 3];
        for (i, p) in parts.iter().enumerate() {
            if p.is_empty()
                || p.len() > 6
                || !p.bytes().all(|b| b.is_ascii_digit())
                || (*p != "0" && p.starts_with('0'))
            {
                return None;
            }
            nums[i] = p.parse().ok()?;
        }
        Some(Version {
            major: nums[0],
            minor: nums[1],
            patch: nums[2],
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// True only for a strictly newer, well-formed version (never a downgrade or reinstall).
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

// ------------------------------------------------------------------ Manifest

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub publisher: Option<String>,
    pub team_id: Option<String>,
}

impl Asset {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        Some(Asset {
            name: obj.get("name")?.as_str()?.to_string(),
            size: obj.get("size")?.as_u64()?,
            sha256: obj.get("sha256")?.as_str()?.to_string(),
            publisher: obj.get("publisher").and_then(Value::as_str).map(str::to_string),
            team_id: obj.get("team_id").and_then(Value::as_str).map(str::to_string),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub schema: u32,
    pub version: String,
    pub tag: String,
    pub published: String,
    pub notes_url: Option<String>,
    pub assets: HashMap<String, Asset>,
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_asset_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// Validate that a URL is HTTPS on an allowed GitHub host with no credentials.
pub fn check_github_https_url(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "updates come only from GitHub over HTTPS".to_string())?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return Err("refused update URL with credentials or non-default port".into());
    }
    let host = authority.to_ascii_lowercase();
    if !GITHUB_HOSTS.contains(&host.as_str()) {
        return Err(format!("refused update host {host:?}: updates come only from GitHub"));
    }
    Ok(())
}

/// Parse and validate `freefall-update.json` for `platform` (e.g. `"windows-x64"`).
pub fn parse_manifest(bytes: &[u8], current: &str, platform: &str) -> Result<(Manifest, Asset), String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    let obj = root.as_object().ok_or("manifest must be a JSON object")?;
    let schema = obj
        .get("schema")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or("manifest missing schema")?;
    if schema != 1 {
        return Err(format!("unsupported manifest schema {schema}"));
    }
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or("manifest missing version")?
        .to_string();
    let tag = obj
        .get("tag")
        .and_then(Value::as_str)
        .ok_or("manifest missing tag")?
        .to_string();
    let published = obj
        .get("published")
        .and_then(Value::as_str)
        .ok_or("manifest missing published")?
        .to_string();
    let notes_url = obj.get("notes_url").and_then(Value::as_str).map(str::to_string);
    let assets_obj = obj
        .get("assets")
        .and_then(Value::as_object)
        .ok_or("manifest missing assets")?;
    let mut assets = HashMap::new();
    for (k, v) in assets_obj {
        if let Some(a) = Asset::from_value(v) {
            assets.insert(k.clone(), a);
        }
    }
    let manifest = Manifest {
        schema,
        version,
        tag,
        published,
        notes_url,
        assets,
    };
    let _ = Version::parse(&manifest.version).ok_or("manifest version is not MAJOR.MINOR.PATCH")?;
    if manifest.tag != format!("v{}", manifest.version) {
        return Err("manifest tag does not match version".into());
    }
    if !is_newer(&manifest.version, current) {
        return Err(format!(
            "the update ({}) would not be newer than {current}, so it was refused",
            manifest.version
        ));
    }
    if let Some(notes) = &manifest.notes_url {
        check_github_https_url(notes)?;
    }
    let asset = manifest
        .assets
        .get(platform)
        .cloned()
        .ok_or_else(|| format!("manifest has no asset for {platform}"))?;
    if !is_valid_asset_name(&asset.name) {
        return Err("manifest asset name is invalid".into());
    }
    if asset.size == 0 || asset.size > MAX_ASSET_BYTES {
        return Err("manifest asset size is out of bounds".into());
    }
    if !is_valid_sha256_hex(&asset.sha256) {
        return Err("manifest asset sha256 is invalid".into());
    }
    Ok((manifest, asset))
}

// ------------------------------------------------------------------ Ed25519 key verification

/// One trusted release signing key from `update_keys.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateKey {
    pub id: String,
    pub public_key: String,
}

/// Parse `update_keys.json` (either `{"keys": [...]}` or a bare JSON array).
pub fn parse_update_keys(bytes: &[u8]) -> Result<Vec<UpdateKey>, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid update keys JSON: {e}"))?;
    let arr = root
        .as_array()
        .or_else(|| root.get("keys").and_then(Value::as_array))
        .ok_or("update keys JSON must be an array or {\"keys\": [...]}")?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or("update key entry must be an object")?;
        let id = obj.get("id").and_then(Value::as_str).ok_or("key missing id")?;
        let pk = obj
            .get("public_key")
            .and_then(Value::as_str)
            .ok_or("key missing public_key")?;
        out.push(UpdateKey {
            id: id.to_string(),
            public_key: pk.to_string(),
        });
    }
    Ok(out)
}

/// Pluggable Ed25519 verifier (real cryptographic implementation or test double).
pub trait SignatureVerifier {
    fn verify_ed25519(&self, public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool;
}

/// Decode standard base64 (ignoring ASCII whitespace, supporting `=` padding).
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() % 4 != 0 {
        return Err("invalid base64 length".into());
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 character".into()),
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err("invalid base64 padding".into());
        }
    }
    Ok(out)
}

/// Verify `manifest_bytes` against `sig_bytes` (raw 64 bytes or base64-encoded
/// 64 bytes) using any key in `keys`. Returns the matching key ID on success.
pub fn verify_manifest_signature(
    manifest_bytes: &[u8],
    sig_bytes: &[u8],
    keys: &[UpdateKey],
    verifier: &dyn SignatureVerifier,
) -> Result<String, String> {
    if keys.is_empty() {
        return Err("this build ships no update signing key".into());
    }
    let sig_vec = if sig_bytes.len() == 64 {
        sig_bytes.to_vec()
    } else {
        let text = std::str::from_utf8(sig_bytes).map_err(|_| "signature is not valid UTF-8 or 64 raw bytes")?;
        base64_decode(text)?
    };
    let sig: [u8; 64] = sig_vec
        .try_into()
        .map_err(|_| "Ed25519 signature must be exactly 64 bytes")?;
    for key in keys {
        let Ok(pk_vec) = base64_decode(&key.public_key) else {
            continue;
        };
        let Ok(pk) = <[u8; 32]>::try_from(pk_vec.as_slice()) else {
            continue;
        };
        if verifier.verify_ed25519(&pk, manifest_bytes, &sig) {
            return Ok(key.id.clone());
        }
    }
    Err("manifest signature did not verify against any trusted update key".into())
}

// ------------------------------------------------------------------ Brain CLI JSON output

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub current: String,
    pub version: String,
    pub tag: String,
    pub notes_url: Option<String>,
    pub releases_url: Option<String>,
    pub asset: Asset,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    Available(Offer),
    Downloaded(Offer),
    UpToDate(String),
    NoKey {
        message: String,
        releases_url: Option<String>,
    },
    NoBuild(String),
    Failed {
        message: String,
        releases_url: Option<String>,
    },
}

/// Parse the JSON object printed by `python -I -m freefall.cli update check|download --json`.
pub fn parse_brain_output(data: &[u8], current: &str) -> UpdateOutcome {
    let text = String::from_utf8_lossy(data);
    let Some(line) = text.lines().rev().find(|l| l.trim_start().starts_with('{')) else {
        return UpdateOutcome::Failed {
            message: UNREADABLE_ANSWER.into(),
            releases_url: None,
        };
    };
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return UpdateOutcome::Failed {
            message: UNREADABLE_ANSWER.into(),
            releases_url: None,
        };
    };
    let Some(obj) = val.as_object() else {
        return UpdateOutcome::Failed {
            message: UNREADABLE_ANSWER.into(),
            releases_url: None,
        };
    };
    let str_field = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_string);
    let Some(status) = str_field("status") else {
        return UpdateOutcome::Failed {
            message: UNREADABLE_ANSWER.into(),
            releases_url: None,
        };
    };
    let releases = str_field("releases_url");
    match status.as_str() {
        "up_to_date" => {
            UpdateOutcome::UpToDate(str_field("message").unwrap_or_else(|| "Freefall is up to date.".into()))
        }
        "no_key" => UpdateOutcome::NoKey {
            message: str_field("message").unwrap_or_else(|| "This build cannot verify updates.".into()),
            releases_url: releases,
        },
        "no_build" => UpdateOutcome::NoBuild(
            str_field("message").unwrap_or_else(|| "There is no build for this Windows PC.".into()),
        ),
        "error" => UpdateOutcome::Failed {
            message: str_field("error").unwrap_or_else(|| UNREADABLE_ANSWER.into()),
            releases_url: releases,
        },
        "available" | "downloaded" => {
            let (Some(version), Some(tag), Some(asset)) = (
                str_field("version"),
                str_field("tag"),
                obj.get("asset").and_then(Asset::from_value),
            ) else {
                return UpdateOutcome::Failed {
                    message: UNREADABLE_ANSWER.into(),
                    releases_url: releases,
                };
            };
            if tag != format!("v{version}") || asset.size == 0 || !is_valid_sha256_hex(&asset.sha256) {
                return UpdateOutcome::Failed {
                    message: UNREADABLE_ANSWER.into(),
                    releases_url: releases,
                };
            }
            if !is_newer(&version, current) {
                return UpdateOutcome::Failed {
                    message: format!("The update would not be newer than {current}, so it was refused."),
                    releases_url: releases,
                };
            }
            let path = str_field("path");
            let offer = Offer {
                current: current.to_string(),
                version,
                tag,
                notes_url: str_field("notes_url"),
                releases_url: releases.clone(),
                asset,
                path: path.clone(),
            };
            if status == "available" {
                return UpdateOutcome::Available(offer);
            }
            let valid_path = path
                .as_deref()
                .is_some_and(|p| !p.is_empty() && (p.starts_with('/') || is_win_abs(p)));
            if !valid_path {
                return UpdateOutcome::Failed {
                    message: UNREADABLE_ANSWER.into(),
                    releases_url: releases,
                };
            }
            UpdateOutcome::Downloaded(offer)
        }
        _ => UpdateOutcome::Failed {
            message: UNREADABLE_ANSWER.into(),
            releases_url: releases,
        },
    }
}

fn is_win_abs(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Parse a progress line from stderr: `{"progress": N, "total": M}`.
pub fn parse_progress_line(line: &str) -> Option<(u64, u64)> {
    let val: Value = serde_json::from_str(line).ok()?;
    let progress = val.get("progress")?.as_u64()?;
    let total = val.get("total")?.as_u64()?;
    (total > 0).then_some((progress, total))
}

pub fn check_arguments(current: &str) -> Vec<String> {
    vec![
        "-m".into(),
        "freefall.cli".into(),
        "update".into(),
        "check".into(),
        "--json".into(),
        "--current".into(),
        current.into(),
        "--platform".into(),
        WINDOWS_PLATFORM.into(),
    ]
}

pub fn download_arguments(current: &str, dir: &str) -> Vec<String> {
    vec![
        "-m".into(),
        "freefall.cli".into(),
        "update".into(),
        "download".into(),
        "--json".into(),
        "--progress".into(),
        "--current".into(),
        current.into(),
        "--platform".into(),
        WINDOWS_PLATFORM.into(),
        "--to".into(),
        dir.into(),
    ]
}

// ------------------------------------------------------------------ Schedule & install gate

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    User,
    Daily,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextAction {
    AskToDownload,
    NotifyOnly,
    TellUser(String),
    StayQuiet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallGate {
    Ready,
    WaitForTask(String),
}

pub fn should_check(trigger: Trigger, daily_opt_in: bool, last_check_secs: Option<i64>, now_secs: i64) -> bool {
    match trigger {
        Trigger::User => true,
        Trigger::Daily => {
            if !daily_opt_in {
                return false;
            }
            match last_check_secs {
                None => true,
                Some(last) => now_secs - last >= 24 * 3600 || now_secs < last,
            }
        }
    }
}

pub fn next_action(outcome: &UpdateOutcome, trigger: Trigger) -> NextAction {
    match (outcome, trigger) {
        (UpdateOutcome::Available(_), Trigger::User) => NextAction::AskToDownload,
        (UpdateOutcome::Available(_), Trigger::Daily) => NextAction::NotifyOnly,
        (UpdateOutcome::Downloaded(_), _) => NextAction::AskToDownload,
        (UpdateOutcome::UpToDate(m), Trigger::User)
        | (UpdateOutcome::NoBuild(m), Trigger::User)
        | (UpdateOutcome::Failed { message: m, .. }, Trigger::User)
        | (UpdateOutcome::NoKey { message: m, .. }, Trigger::User) => NextAction::TellUser(m.clone()),
        _ => NextAction::StayQuiet,
    }
}

pub fn install_gate(task_running: bool) -> InstallGate {
    if task_running {
        InstallGate::WaitForTask(STOP_TASK_FIRST.into())
    } else {
        InstallGate::Ready
    }
}

// ------------------------------------------------------------------ Pure-Rust SHA-256 & MSI verification

/// FIPS 180-4 SHA-256 hasher (streaming, zero external dependencies).
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let zeros = [0u8; 64];
            let rem = 64 - self.buf_len;
            self.update(&zeros[..rem]);
        }
        let pad = 56 - self.buf_len;
        let zeros = [0u8; 56];
        self.update(&zeros[..pad]);
        self.update(&bit_len.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        for b in digest {
            use fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(chunk.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

/// Verify a downloaded MSI file's exact byte size and SHA-256 digest before launch.
pub fn verify_msi_file(path: &Path, expected_sha256: &str, expected_size: u64) -> Result<(), String> {
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("expected SHA-256 is not a 64-character lowercase hex digest".into());
    }
    if expected_size == 0 || expected_size > MAX_ASSET_BYTES {
        return Err("expected MSI size is out of bounds".into());
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot stat downloaded MSI: {e}"))?;
    if !meta.is_file() {
        return Err("downloaded MSI path is not a regular file".into());
    }
    if meta.len() != expected_size {
        return Err(format!(
            "downloaded MSI size {} does not match manifest size {expected_size}",
            meta.len()
        ));
    }
    let mut file = File::open(path).map_err(|e| format!("cannot open downloaded MSI: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed reading downloaded MSI: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > expected_size {
            return Err("downloaded MSI grew beyond expected size while reading".into());
        }
        hasher.update(&buf[..n]);
    }
    let got = hasher.finalize_hex();
    if got != expected_sha256 {
        return Err(format!(
            "downloaded MSI SHA-256 mismatch (got {got}, expected {expected_sha256})"
        ));
    }
    Ok(())
}

// ------------------------------------------------------------------ Health / rollback state

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateState {
    pub from_version: String,
    pub to_version: String,
    pub launches: u32,
    pub brain_failures: u32,
    pub healthy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateHealth {
    NothingPending,
    Confirmed,
    Watching { failures: u32 },
    OfferRollback { to: String },
}

impl UpdateState {
    pub fn record_brain(&mut self, ok: bool, running_version: &str) -> UpdateHealth {
        if self.to_version != running_version {
            return UpdateHealth::NothingPending;
        }
        if self.healthy {
            return UpdateHealth::Confirmed;
        }
        if ok {
            self.healthy = true;
            self.brain_failures = 0;
            return UpdateHealth::Confirmed;
        }
        self.brain_failures += 1;
        if self.brain_failures >= FAILURES_BEFORE_ROLLBACK {
            UpdateHealth::OfferRollback {
                to: self.from_version.clone(),
            }
        } else {
            UpdateHealth::Watching {
                failures: self.brain_failures,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_strict_newer_check() {
        assert_eq!(
            Version::parse("0.2.1"),
            Some(Version {
                major: 0,
                minor: 2,
                patch: 1
            })
        );
        assert_eq!(Version::parse("v0.2.1"), None);
        assert_eq!(Version::parse("0.02.1"), None);
        assert_eq!(Version::parse("1.2"), None);
        assert_eq!(Version::parse("1.2.3-rc1"), None);
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
    }

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn manifest_parsing_and_validation() {
        let hash = sha256_hex(b"fake-msi-payload");
        let manifest_json = format!(
            r#"{{
                "schema": 1,
                "version": "0.3.0",
                "tag": "v0.3.0",
                "published": "2026-12-01T00:00:00Z",
                "notes_url": "https://github.com/walidboulanouar/freefall/releases/tag/v0.3.0",
                "assets": {{
                    "windows-x64": {{
                        "name": "Freefall-0.3.0-x64.msi",
                        "size": 16,
                        "sha256": "{hash}",
                        "publisher": "CN=Freefall"
                    }}
                }}
            }}"#
        );
        let (m, asset) = parse_manifest(manifest_json.as_bytes(), "0.2.0", WINDOWS_PLATFORM).unwrap();
        assert_eq!(m.version, "0.3.0");
        assert_eq!(asset.name, "Freefall-0.3.0-x64.msi");
        // Downgrade or same version refused.
        assert!(parse_manifest(manifest_json.as_bytes(), "0.3.0", WINDOWS_PLATFORM).is_err());
        assert!(parse_manifest(manifest_json.as_bytes(), "0.4.0", WINDOWS_PLATFORM).is_err());
        // Non-GitHub host refused.
        assert!(check_github_https_url("https://evil.example/a.msi").is_err());
        assert!(check_github_https_url("http://github.com/a.msi").is_err());
        assert!(check_github_https_url(concat!("https://user", "@github.com/a.msi")).is_err());
    }

    #[test]
    fn ed25519_signature_verification_flow() {
        struct FakeVerifier {
            expected_pk: [u8; 32],
            expected_sig: [u8; 64],
        }
        impl SignatureVerifier for FakeVerifier {
            fn verify_ed25519(&self, pk: &[u8; 32], _msg: &[u8], sig: &[u8; 64]) -> bool {
                pk == &self.expected_pk && sig == &self.expected_sig
            }
        }
        let pk = [7u8; 32];
        let sig = [9u8; 64];
        let pk_b64 = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";
        assert_eq!(base64_decode(pk_b64).unwrap(), pk);
        let keys_json = format!(r#"{{"keys":[{{"id":"release-2026","public_key":"{pk_b64}"}}]}}"#);
        let keys = parse_update_keys(keys_json.as_bytes()).unwrap();
        let verifier = FakeVerifier {
            expected_pk: pk,
            expected_sig: sig,
        };
        assert_eq!(
            verify_manifest_signature(b"manifest", &sig, &keys, &verifier).unwrap(),
            "release-2026"
        );
        assert!(verify_manifest_signature(b"manifest", &[0u8; 64], &keys, &verifier).is_err());
        assert!(verify_manifest_signature(b"manifest", &sig, &[], &verifier).is_err());
    }

    #[test]
    fn verifies_msi_file_sha256_and_size() {
        let dir = std::env::temp_dir().join(format!("freefall-upd-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let msi = dir.join("Freefall-0.3.0-x64.msi");
        let payload = b"MSI-BINARY-TEST-PAYLOAD-1234567890";
        std::fs::write(&msi, payload).unwrap();
        let digest = sha256_hex(payload);

        assert!(verify_msi_file(&msi, &digest, payload.len() as u64).is_ok());
        assert!(verify_msi_file(&msi, &digest, payload.len() as u64 + 1).is_err());
        assert!(verify_msi_file(&msi, &"0".repeat(64), payload.len() as u64).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn brain_output_progress_schedule_and_rollback_state() {
        let hash = sha256_hex(b"x");
        let avail = format!(
            r#"{{"status":"available","version":"0.3.0","tag":"v0.3.0","asset":{{"name":"Freefall.msi","size":10,"sha256":"{hash}"}}}}"#
        );
        let outcome = parse_brain_output(avail.as_bytes(), "0.2.0");
        assert!(matches!(outcome, UpdateOutcome::Available(ref o) if o.version == "0.3.0"));
        assert_eq!(next_action(&outcome, Trigger::User), NextAction::AskToDownload);
        assert_eq!(next_action(&outcome, Trigger::Daily), NextAction::NotifyOnly);

        // Downgrade refused in brain output too.
        assert!(matches!(
            parse_brain_output(avail.as_bytes(), "0.3.0"),
            UpdateOutcome::Failed { .. }
        ));

        assert_eq!(parse_progress_line(r#"{"progress":50,"total":100}"#), Some((50, 100)));
        assert_eq!(parse_progress_line(r#"{"progress":0,"total":0}"#), None);
        assert!(!should_check(Trigger::Daily, false, None, 100_000));
        assert!(should_check(Trigger::Daily, true, Some(0), 24 * 3600));
        assert!(!should_check(Trigger::Daily, true, Some(100), 200));
        assert!(should_check(Trigger::User, false, Some(100), 200));
        assert_eq!(install_gate(false), InstallGate::Ready);
        assert!(matches!(install_gate(true), InstallGate::WaitForTask(_)));

        let mut st = UpdateState {
            from_version: "0.2.0".into(),
            to_version: "0.3.0".into(),
            launches: 1,
            brain_failures: 0,
            healthy: false,
        };
        assert_eq!(st.record_brain(false, "0.3.0"), UpdateHealth::Watching { failures: 1 });
        assert_eq!(
            st.record_brain(false, "0.3.0"),
            UpdateHealth::OfferRollback { to: "0.2.0".into() }
        );
    }
}
