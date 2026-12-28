use std::sync::Mutex;

use crate::ProviderError;

/// Credential persistence interface. Implementations must not store plaintext.
pub trait TokenStore: Send + Sync {
    /// Read encrypted credential bytes, if present.
    fn load(&self) -> Result<Option<Vec<u8>>, ProviderError>;
    /// Atomically replace encrypted credential bytes.
    fn save(&self, encrypted_payload: &[u8]) -> Result<(), ProviderError>;
    /// Remove persisted credentials.
    fn clear(&self) -> Result<(), ProviderError>;
}

/// Explicit opt-in token storage that exists only for this process session.
#[derive(Default)]
pub struct SessionTokenStore {
    contents: Mutex<Option<Vec<u8>>>,
}

impl TokenStore for SessionTokenStore {
    fn load(&self) -> Result<Option<Vec<u8>>, ProviderError> {
        self.contents
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| ProviderError::Io)
    }

    fn save(&self, encrypted_payload: &[u8]) -> Result<(), ProviderError> {
        *self.contents.lock().map_err(|_| ProviderError::Io)? = Some(encrypted_payload.to_vec());
        Ok(())
    }

    fn clear(&self) -> Result<(), ProviderError> {
        *self.contents.lock().map_err(|_| ProviderError::Io)? = None;
        Ok(())
    }
}

/// Windows current-user DPAPI-backed token store.
///
/// The payload is protected with `CRYPTPROTECT_UI_FORBIDDEN`; writes use an
/// encrypted temporary file and atomic replacement. There is no plaintext
/// fallback on any failure.
pub struct WindowsTokenStore {
    #[cfg(windows)]
    path: std::path::PathBuf,
}

impl WindowsTokenStore {
    /// Use the per-user local application-data directory.
    #[cfg(windows)]
    pub fn new() -> Result<Self, ProviderError> {
        let root = dirs::data_local_dir().ok_or(ProviderError::Io)?;
        Ok(Self {
            path: root.join("MusicMinder").join("onedrive-tokens.dpapi"),
        })
    }

    /// Protected storage is intentionally unavailable outside Windows.
    #[cfg(not(windows))]
    pub fn new() -> Result<Self, ProviderError> {
        Err(ProviderError::UnsupportedPlatform)
    }

    /// Use a specific file path, primarily for application-managed locations.
    #[cfg(windows)]
    pub fn at_path(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    /// File paths are not usable for protected credentials on other platforms.
    #[cfg(not(windows))]
    pub fn at_path(_path: std::path::PathBuf) -> Result<Self, ProviderError> {
        Err(ProviderError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
impl TokenStore for WindowsTokenStore {
    fn load(&self) -> Result<Option<Vec<u8>>, ProviderError> {
        use std::fs;

        if !self.path.exists() {
            return Ok(None);
        }
        let encrypted = fs::read(&self.path).map_err(|_| ProviderError::Io)?;
        unprotect(&encrypted).map(Some)
    }

    fn save(&self, payload: &[u8]) -> Result<(), ProviderError> {
        use std::{
            fs::{self, OpenOptions},
            io::Write,
            sync::atomic::{AtomicU64, Ordering},
        };

        let encrypted = protect(payload)?;
        let parent = self.path.parent().ok_or(ProviderError::Io)?;
        fs::create_dir_all(parent).map_err(|_| ProviderError::Io)?;
        static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
        let temporary = loop {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = self
                .path
                .with_file_name(format!(".onedrive-token-{}-{id}.tmp", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    if file.write_all(&encrypted).is_err() || file.sync_all().is_err() {
                        let _ = fs::remove_file(&path);
                        return Err(ProviderError::Io);
                    }
                    break path;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(ProviderError::Io),
            }
        };
        if fs::rename(&temporary, &self.path).is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(ProviderError::Io);
        }
        Ok(())
    }

    fn clear(&self) -> Result<(), ProviderError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(ProviderError::Io),
        }
    }
}

#[cfg(not(windows))]
impl TokenStore for WindowsTokenStore {
    fn load(&self) -> Result<Option<Vec<u8>>, ProviderError> {
        Err(ProviderError::UnsupportedPlatform)
    }

    fn save(&self, _payload: &[u8]) -> Result<(), ProviderError> {
        Err(ProviderError::UnsupportedPlatform)
    }

    fn clear(&self) -> Result<(), ProviderError> {
        Err(ProviderError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
fn protect(payload: &[u8]) -> Result<Vec<u8>, ProviderError> {
    use std::{ffi::c_void, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData},
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: payload
            .len()
            .try_into()
            .map_err(|_| ProviderError::Persistence)?,
        pbData: payload.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    // DPAPI encrypts under the current Windows user's profile.
    let success = unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            ptr::null(),
            ptr::null_mut::<c_void>(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if success == 0 || output.pbData.is_null() {
        return Err(ProviderError::Persistence);
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(bytes)
}

#[cfg(windows)]
fn unprotect(payload: &[u8]) -> Result<Vec<u8>, ProviderError> {
    use std::{ffi::c_void, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        },
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: payload
            .len()
            .try_into()
            .map_err(|_| ProviderError::Persistence)?,
        pbData: payload.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let success = unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            ptr::null(),
            ptr::null_mut::<c_void>(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if success == 0 || output.pbData.is_null() {
        return Err(ProviderError::Persistence);
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_store_roundtrips_and_clears_only_in_memory() {
        let store = SessionTokenStore::default();
        store.save(b"session payload").unwrap();
        assert_eq!(store.load().unwrap(), Some(b"session payload".to_vec()));
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn protected_store_fails_explicitly_off_windows() {
        assert!(matches!(
            WindowsTokenStore::new(),
            Err(ProviderError::UnsupportedPlatform)
        ));
    }
}
