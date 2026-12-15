use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Normalize a path for cross-call file identity comparison (handles relative
/// paths, symlinks when present, and Windows case/slash/verbatim differences).
pub(crate) fn normalized_file_identity(path: &Path) -> PathBuf {
    let resolved = if let Ok(canonical) = fs::canonicalize(path) {
        canonical
    } else if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name())
        && let Ok(canonical_parent) = fs::canonicalize(parent)
    {
        canonical_parent.join(file_name)
    } else if path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    #[cfg(windows)]
    {
        let stripped = crate::backend::strip_windows_verbatim_prefix(&resolved.to_string_lossy());
        PathBuf::from(stripped.replace('/', r"\").to_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Publish a completed file on the same filesystem without replacing a racing writer.
pub(crate) fn move_no_replace(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        // MoveFileW has no replace-existing flag; existing files are never overwritten.
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileW(source.as_ptr(), target.as_ptr())
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source = CString::new(source.as_os_str().as_bytes())?;
        let target = CString::new(target.as_os_str().as_bytes())?;
        // Atomic same-filesystem move without replacement, including exFAT/FAT.
        // Do not fall back to exists()+rename(), which could overwrite a racing writer.
        #[cfg(target_os = "linux")]
        let result = {
            unsafe extern "C" {
                fn renameat2(
                    oldfd: i32,
                    old: *const std::ffi::c_char,
                    newfd: i32,
                    new: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            // AT_FDCWD=-100; RENAME_NOREPLACE=1.
            unsafe { renameat2(-100, source.as_ptr(), -100, target.as_ptr(), 1) }
        };
        #[cfg(target_os = "macos")]
        let result = {
            unsafe extern "C" {
                fn renamex_np(
                    old: *const std::ffi::c_char,
                    new: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            // RENAME_EXCL=0x4.
            unsafe { renamex_np(source.as_ptr(), target.as_ptr(), 0x4) }
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        std::fs::hard_link(source, target)?;
        std::fs::remove_file(source)?;
    }
    Ok(())
}
