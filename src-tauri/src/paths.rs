//! Where the app keeps its files.

use std::path::PathBuf;

/// The folder of this user's app data, like `dirs::data_local_dir`, which
/// knows no answer on Android.
pub fn data_local_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        android_files_dir()
    }
    #[cfg(not(target_os = "android"))]
    {
        dirs::data_local_dir()
    }
}

/// For files that may go, like `dirs::cache_dir`.
pub fn cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        Some(android_files_dir()?.parent()?.join("cache"))
    }
    #[cfg(not(target_os = "android"))]
    {
        dirs::cache_dir().or_else(dirs::data_local_dir)
    }
}

/// The app's private folder, which only it can read. Android names an app's
/// process after its package.
#[cfg(target_os = "android")]
fn android_files_dir() -> Option<PathBuf> {
    let line = std::fs::read("/proc/self/cmdline").ok()?;
    let name = line.split(|b| *b == 0).next()?;
    let package = std::str::from_utf8(name).ok()?.split(':').next()?;
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '_';
    if package.is_empty() || !package.chars().all(valid) {
        return None;
    }
    Some(PathBuf::from("/data/data").join(package).join("files"))
}
