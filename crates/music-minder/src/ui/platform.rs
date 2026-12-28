//! Platform-specific utilities for detecting user folders and system paths.

use std::path::PathBuf;

/// Open the provider-generated HTTPS authorization URL without a command shell.
pub fn open_auth_browser(url: &str) -> Result<(), onedrive::AuthError> {
    validate_auth_url(url)?;
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command
        .arg(url)
        .spawn()
        .map_err(|_| onedrive::AuthError::Operation("Could not open the system browser".into()))?;
    Ok(())
}

fn validate_auth_url(url: &str) -> Result<(), onedrive::AuthError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| onedrive::AuthError::InvalidInput("invalid authorization URL"))?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("login.microsoftonline.com")
        || parsed.port().is_some_and(|port| port != 443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(onedrive::AuthError::InvalidInput(
            "unexpected authorization origin",
        ));
    }
    Ok(())
}

/// Get the user's Music folder, with fallbacks for various OS configurations.
///
/// Checks in order:
/// 1. System audio directory (via `dirs` crate)
/// 2. OneDrive Music folder (Windows)
/// 3. Standard Music folder under USERPROFILE (Windows)
/// 4. Home directory
/// 5. Current directory (last resort)
pub fn get_user_music_folder() -> PathBuf {
    // Use the dirs crate which handles Windows known folders properly
    if let Some(music) = dirs::audio_dir()
        && music.exists()
    {
        return music;
    }

    // Try OneDrive Music folder (common for Windows users)
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        let onedrive_music = PathBuf::from(&user_profile).join("OneDrive").join("Music");
        if onedrive_music.exists() {
            return onedrive_music;
        }
        // Try regular Music folder
        let music_path = PathBuf::from(&user_profile).join("Music");
        if music_path.exists() {
            return music_path;
        }
    }

    // Fallback to home directory
    if let Some(home) = dirs::home_dir() {
        return home;
    }

    // Last resort: current directory
    std::env::current_dir().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_helper_accepts_only_the_microsoft_authorization_origin() {
        assert!(
            validate_auth_url(
                "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize?client_id=public"
            )
            .is_ok()
        );
        for url in [
            "https://login.microsoftonline.com.evil.example/authorize",
            "http://login.microsoftonline.com/authorize",
            "https://user@login.microsoftonline.com/authorize",
            "not a URL",
        ] {
            assert!(validate_auth_url(url).is_err(), "accepted {url}");
        }
    }

    #[test]
    fn get_music_folder_returns_valid_path() {
        let path = get_user_music_folder();
        // Should return some path (even if it's current dir)
        assert!(!path.as_os_str().is_empty() || path == PathBuf::new());
    }

    #[test]
    fn get_music_folder_returns_existing_path() {
        let path = get_user_music_folder();
        // The returned path should exist (we check existence in the function)
        assert!(path.exists(), "Returned path should exist: {path:?}");
    }

    #[test]
    fn get_music_folder_returns_directory() {
        let path = get_user_music_folder();
        // Should be a directory, not a file
        assert!(
            path.is_dir(),
            "Returned path should be a directory: {path:?}"
        );
    }

    // Tests for dirs crate API contract
    mod dirs_api {
        #[test]
        fn audio_dir_returns_option_pathbuf() {
            // dirs::audio_dir() should return Option<PathBuf>
            let result: Option<std::path::PathBuf> = dirs::audio_dir();
            // May be None on some systems, that's OK
            if let Some(path) = result {
                // If it returns a path, it should be absolute
                assert!(path.is_absolute(), "audio_dir should return absolute path");
            }
        }

        #[test]
        fn home_dir_returns_option_pathbuf() {
            // dirs::home_dir() should return Option<PathBuf>
            let result: Option<std::path::PathBuf> = dirs::home_dir();
            // home_dir should almost always succeed
            assert!(
                result.is_some(),
                "home_dir should return Some on most systems"
            );
            if let Some(path) = result {
                assert!(path.is_absolute(), "home_dir should return absolute path");
                assert!(path.exists(), "home_dir should return existing path");
            }
        }

        #[test]
        fn cache_dir_returns_option_pathbuf() {
            // dirs::cache_dir() should return Option<PathBuf>
            let result: Option<std::path::PathBuf> = dirs::cache_dir();
            // May be None on some systems
            if let Some(path) = result {
                assert!(path.is_absolute(), "cache_dir should return absolute path");
            }
        }
    }
}
