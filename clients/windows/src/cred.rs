//! Windows Credential Manager store for provider API keys.
//!
//! Keys are stored as Windows Generic Credentials under the target prefix
//! `Freefall:<KEY_NAME>` (for example `Freefall:OPENAI_API_KEY`). Values are
//! never written to disk or printed to logs; they are only injected into the
//! bundled brain child process's environment when not already set.

use std::collections::HashMap;
use std::sync::Mutex;

pub const TARGET_PREFIX: &str = "Freefall:";

/// Provider API key environment variables managed by Freefall.
pub const PROVIDER_KEYS: [&str; 5] = [
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
];

/// Validate a credential key name and format its Windows Credential Manager target.
pub fn target_name(key: &str) -> Result<String, String> {
    let k = key.trim();
    if k.is_empty()
        || k.len() > 64
        || !k
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(format!("invalid credential key name: {key:?}"));
    }
    Ok(format!("{TARGET_PREFIX}{k}"))
}

/// Abstract credential store: [`WinCredStore`] on Windows, [`MemoryCredStore`] in tests.
pub trait CredStore {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<bool, String>;
    fn has(&self, key: &str) -> Result<bool, String> {
        Ok(self.get(key)?.is_some())
    }
}

/// Collect stored provider keys that are not already present in the environment.
/// Empty or whitespace-only values are skipped; errors from individual reads
/// are ignored so a missing or locked store never blocks startup.
pub fn collect_provider_keys(store: &dyn CredStore, env_present: &dyn Fn(&str) -> bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for key in PROVIDER_KEYS {
        if env_present(key) {
            continue;
        }
        if let Ok(Some(val)) = store.get(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push((key.to_string(), trimmed.to_string()));
            }
        }
    }
    out
}

/// In-memory credential store for cross-OS unit tests.
#[derive(Default)]
pub struct MemoryCredStore {
    entries: Mutex<HashMap<String, String>>,
}

impl MemoryCredStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CredStore for MemoryCredStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        let target = target_name(key)?;
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map.get(&target).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        let target = target_name(key)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err("credential value must not be empty".into());
        }
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(target, trimmed.to_string());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<bool, String> {
        let target = target_name(key)?;
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map.remove(&target).is_some())
    }
}

/// Default credential store for this OS: Windows Credential Manager on Windows,
/// an empty in-memory store elsewhere.
pub fn default_store() -> Box<dyn CredStore> {
    #[cfg(windows)]
    {
        Box::new(WinCredStore)
    }
    #[cfg(not(windows))]
    {
        Box::new(MemoryCredStore::new())
    }
}

#[cfg(windows)]
pub struct WinCredStore;

#[cfg(windows)]
impl WinCredStore {
    fn wide(s: &str) -> Vec<u16> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }
}

#[cfg(windows)]
impl CredStore for WinCredStore {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW};
        use windows::core::PCWSTR;

        let target = target_name(key)?;
        let target_w = Self::wide(&target);
        let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: target_w is null-terminated; CredReadW allocates *ptr on success,
        // which we always release with CredFree.
        let res = unsafe { CredReadW(PCWSTR(target_w.as_ptr()), CRED_TYPE_GENERIC, Some(0), &mut ptr) };
        match res {
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
            Err(e) => Err(format!("CredReadW failed for {target}: {e}")),
            Ok(()) => {
                if ptr.is_null() {
                    return Ok(None);
                }
                // SAFETY: ptr is a valid CREDENTIALW allocated by CredReadW.
                let value = unsafe {
                    let cred = &*ptr;
                    let len = cred.CredentialBlobSize as usize;
                    if cred.CredentialBlob.is_null() || len == 0 {
                        None
                    } else {
                        let slice = std::slice::from_raw_parts(cred.CredentialBlob, len);
                        String::from_utf8(slice.to_vec()).ok()
                    }
                };
                // SAFETY: matches CredReadW allocation.
                unsafe { CredFree(ptr.cast()) };
                Ok(value)
            }
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        use windows::Win32::Security::Credentials::{
            CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredWriteW,
        };
        use windows::core::PWSTR;

        let target = target_name(key)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err("credential value must not be empty".into());
        }
        let mut target_w = Self::wide(&target);
        let mut user_w = Self::wide(key);
        let mut blob = trimmed.as_bytes().to_vec();
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target_w.as_mut_ptr()),
            CredentialBlobSize: u32::try_from(blob.len()).map_err(|_| "credential value too large")?,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(user_w.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: all pointers in `cred` stay valid for the duration of CredWriteW.
        let res = unsafe { CredWriteW(&cred, 0) };
        // Wipe secret bytes from temporary buffer.
        blob.fill(0);
        res.map_err(|e| format!("CredWriteW failed for {target}: {e}"))
    }

    fn delete(&self, key: &str) -> Result<bool, String> {
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
        use windows::core::PCWSTR;

        let target = target_name(key)?;
        let target_w = Self::wide(&target);
        // SAFETY: target_w is a valid null-terminated UTF-16 string.
        let res = unsafe { CredDeleteW(PCWSTR(target_w.as_ptr()), CRED_TYPE_GENERIC, Some(0)) };
        match res {
            Ok(()) => Ok(true),
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(false),
            Err(e) => Err(format!("CredDeleteW failed for {target}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_name_validates_and_prefixes() {
        assert_eq!(target_name("OPENAI_API_KEY").unwrap(), "Freefall:OPENAI_API_KEY");
        assert!(target_name("").is_err());
        assert!(target_name("openai_api_key").is_err());
        assert!(target_name("BAD KEY").is_err());
        assert!(target_name("BAD\0KEY").is_err());
    }

    #[test]
    fn memory_store_crud_and_provider_collection() {
        let store = MemoryCredStore::new();
        assert!(!store.has("OPENAI_API_KEY").unwrap());
        assert_eq!(store.get("OPENAI_API_KEY").unwrap(), None);
        assert!(store.set("OPENAI_API_KEY", "   ").is_err());

        store.set("OPENAI_API_KEY", "  sk-test-123  ").unwrap();
        store.set("ANTHROPIC_API_KEY", "sk-ant-456").unwrap();
        assert!(store.has("OPENAI_API_KEY").unwrap());
        assert_eq!(store.get("OPENAI_API_KEY").unwrap().as_deref(), Some("sk-test-123"));

        // Environment already has OPENAI_API_KEY -> only ANTHROPIC_API_KEY is collected.
        let collected = collect_provider_keys(&store, &|k| k == "OPENAI_API_KEY");
        assert_eq!(collected, vec![("ANTHROPIC_API_KEY".into(), "sk-ant-456".into())]);

        assert!(store.delete("OPENAI_API_KEY").unwrap());
        assert!(!store.delete("OPENAI_API_KEY").unwrap());
        assert!(!store.has("OPENAI_API_KEY").unwrap());
    }
}
