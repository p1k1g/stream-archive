use anyhow::{Context, Result};
use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub const RUNTIME_LOCK_FILE_NAME: &str = "stream-archive.runtime.lock";
#[cfg(unix)]
const RUNTIME_CONTROL_SOCKET_PREFIX: &str = "stream-archive-";

pub struct RuntimeOwnerGuard {
    file: File,
    path: PathBuf,
}

impl RuntimeOwnerGuard {
    pub fn acquire(database_path: &Path) -> Result<Self> {
        Self::try_acquire(database_path)?.ok_or_else(|| {
            anyhow::anyhow!(
                "another Stream Archive runtime owns {}",
                runtime_lock_path(database_path)
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| "the canonical data directory".into())
            )
        })
    }

    pub fn try_acquire(database_path: &Path) -> Result<Option<Self>> {
        let path = runtime_lock_path(database_path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create runtime lock directory {}",
                    parent.display()
                )
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open runtime owner lock {}", path.display()))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(error) if lock_is_contended(&error) => Ok(None),
            Err(error) => Err(error).with_context(|| {
                format!("failed to acquire runtime owner lock {}", path.display())
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RuntimeOwnerGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

fn lock_is_contended(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(32 | 33)) {
        return true;
    }
    error.kind() == ErrorKind::WouldBlock
}

pub fn runtime_owner_active(database_path: &Path) -> Result<bool> {
    Ok(RuntimeOwnerGuard::try_acquire(database_path)?.is_none())
}

pub fn runtime_lock_path(database_path: &Path) -> Result<PathBuf> {
    let parent = database_path
        .parent()
        .context("database path has no parent directory")?;
    Ok(parent.join(RUNTIME_LOCK_FILE_NAME))
}

fn hash_prefix_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn canonical_database_identity_path(database_path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(database_path) {
        return canonical;
    }
    if let (Some(parent), Some(file_name)) = (database_path.parent(), database_path.file_name())
        && let Ok(canonical_parent) = fs::canonicalize(parent)
    {
        return canonical_parent.join(file_name);
    }
    if database_path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(database_path);
    }
    database_path.to_path_buf()
}

/// Stable 24-hex-char identifier scoped to the canonical database path.
/// Used for per-installation single-instance window activation without global collisions.
pub fn runtime_instance_id(database_path: &Path) -> String {
    let resolved = canonical_database_identity_path(database_path);
    #[cfg(windows)]
    {
        let stripped = crate::backend::strip_windows_verbatim_prefix(&resolved.to_string_lossy());
        let normalized = stripped.replace('/', r"\").to_lowercase();
        hash_prefix_hex(normalized.as_bytes())
    }
    #[cfg(not(windows))]
    {
        hash_prefix_hex(resolved.as_os_str().as_encoded_bytes())
    }
}

#[cfg(unix)]
pub fn runtime_control_socket_path(database_path: &Path) -> Result<PathBuf> {
    let suffix = hash_prefix_hex(database_path.as_os_str().as_encoded_bytes());
    Ok(std::env::temp_dir().join(format!("{RUNTIME_CONTROL_SOCKET_PREFIX}{suffix}.sock")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn runtime_control_socket_path_is_short_and_stable_for_long_unicode_data_paths() {
        let long = std::env::temp_dir()
            .join("Stream Archive 매우 긴 데이터 경로 🎬")
            .join("nested directory with spaces")
            .join("stream-archive.db");
        let first = runtime_control_socket_path(&long).unwrap();
        let second = runtime_control_socket_path(&long).unwrap();
        assert_eq!(first, second);
        assert!(
            first
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(RUNTIME_CONTROL_SOCKET_PREFIX)
        );
        assert!(
            first.as_os_str().as_encoded_bytes().len() < 100,
            "Unix socket path must stay below conservative sockaddr_un limits: {}",
            first.display()
        );
    }

    #[test]
    fn owner_lock_blocks_second_owner_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("stream-archive.db");
        let first = RuntimeOwnerGuard::acquire(&db).unwrap();
        assert!(runtime_owner_active(&db).unwrap());
        drop(first);
        assert!(!runtime_owner_active(&db).unwrap());
    }

    #[test]
    fn runtime_instance_id_is_stable_and_isolates_distinct_data_dirs() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let db_a = dir_a.path().join("stream-archive.db");
        let db_b = dir_b.path().join("stream-archive.db");

        let id_a1 = runtime_instance_id(&db_a);
        let id_a2 = runtime_instance_id(&db_a);
        let id_b = runtime_instance_id(&db_b);
        assert_eq!(id_a1.len(), 24);
        assert_eq!(id_a1, id_a2);
        assert_ne!(id_a1, id_b);

        #[cfg(windows)]
        {
            let upper_slashes =
                PathBuf::from(db_a.to_string_lossy().replace('\\', "/").to_uppercase());
            let verbatim = PathBuf::from(format!(r"\\?\{}", db_a.display()));
            assert_eq!(id_a1, runtime_instance_id(&upper_slashes));
            assert_eq!(id_a1, runtime_instance_id(&verbatim));
        }
    }
}
