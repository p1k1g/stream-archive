use crate::{backend::LogBuffer, primary_config::validate_setting_updates, store::Store};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::Mutex;

const BACKUP_PREFIX: &str = "stream_archive_";
const DEFAULT_INTERVAL_HOURS: u64 = 24;
const DEFAULT_KEEP_COUNT: usize = 10;
const DEFAULT_RETENTION_DAYS: i64 = 3;
const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(600);
const BACKUP_SETTING_KEYS: &[&str] = &[
    "BACKUP_ENABLED",
    "BACKUP_INTERVAL_HOURS",
    "BACKUP_KEEP_COUNT",
    "BACKUP_RETENTION_DAYS",
    "BACKUP_DIR",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupPolicy {
    pub enabled: bool,
    pub interval_hours: u64,
    pub keep_count: usize,
    pub retention_days: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupPreflightState {
    pub directory: PathBuf,
    pub policy: BackupPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupMetadata {
    version: u32,
    created_at: String,
    kind: String,
    source: String,
    sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupInfo {
    pub file_name: String,
    pub created_at: String,
    pub kind: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub integrity: String,
    #[serde(default)]
    pub checked_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupSnapshot {
    pub directory: String,
    pub directory_editable: bool,
    pub policy: BackupPolicy,
    pub backups: Vec<BackupInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreOutcome {
    pub restored: BackupInfo,
    pub safety_backup: BackupInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_warning: Option<String>,
}

// Listing only. Restore and retention must verify the actual files independently.
type ListingCache = BTreeMap<PathBuf, CachedInspection>;

struct CachedInspection {
    stamp: [(u64, SystemTime); 2],
    checked: Instant,
    info: BackupInfo,
}

fn listing_stamp(path: &Path) -> Option<[(u64, SystemTime); 2]> {
    fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
        let meta = fs::symlink_metadata(path).ok()?;
        meta.is_file()
            .then_some((meta.len(), meta.modified().ok()?))
    }
    for suffix in ["db-wal", "db-journal"] {
        // Read-only quick_check can leave an empty WAL behind.
        match fs::symlink_metadata(path.with_extension(suffix)) {
            Ok(meta) if meta.is_file() && meta.len() == 0 => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some([stamp(path)?, stamp(&path.with_extension("db.json"))?])
}

#[derive(Clone)]
pub struct BackupManager {
    store: Store,
    default_backup_dir: Arc<PathBuf>,
    env_override: bool,
    operation: Arc<Mutex<ListingCache>>,
}

impl BackupManager {
    pub fn open(store: Store, backend_dir: &Path) -> Result<Self> {
        let env_override = env::var("STREAM_ARCHIVE_BACKUP_DIR")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        let default_backup_dir = resolve_backup_dir(backend_dir)?;
        let manager = Self {
            store,
            default_backup_dir: Arc::new(default_backup_dir),
            env_override,
            operation: Arc::new(Mutex::new(ListingCache::new())),
        };
        manager.ensure_policy_defaults()?;
        Ok(manager)
    }

    pub fn backup_dir(&self) -> PathBuf {
        let settings = self
            .store
            .settings_for_keys(&["BACKUP_DIR"])
            .unwrap_or_default();
        backup_directory_from_settings(
            self.default_backup_dir.as_ref(),
            self.env_override,
            &settings,
        )
    }

    /// Resolve backup policy and directory from already-loaded canonical
    /// settings without creating directories or mutating persistence.
    pub fn preflight_state(
        backend_dir: &Path,
        settings: &BTreeMap<String, String>,
    ) -> Result<BackupPreflightState> {
        let env_override = env::var("STREAM_ARCHIVE_BACKUP_DIR")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        let default_backup_dir = resolve_backup_dir(backend_dir)?;
        Ok(BackupPreflightState {
            directory: backup_directory_from_settings(&default_backup_dir, env_override, settings),
            policy: backup_policy_from_settings(settings),
        })
    }

    pub fn backup_dir_editable(&self) -> bool {
        !self.env_override
    }

    pub fn ensure_policy_defaults(&self) -> Result<()> {
        let mut defaults = BTreeMap::new();
        for (key, value) in [
            ("BACKUP_ENABLED", "Y"),
            ("BACKUP_INTERVAL_HOURS", "24"),
            ("BACKUP_KEEP_COUNT", "10"),
            ("BACKUP_RETENTION_DAYS", "3"),
            ("BACKUP_DIR", ""),
        ] {
            if self.store.setting_value(key)?.is_none() {
                defaults.insert(key.to_string(), value.to_string());
            }
        }
        if !defaults.is_empty() {
            self.store.sync_settings(&defaults, "runtime-default")?;
        }
        Ok(())
    }

    pub fn policy(&self) -> Result<BackupPolicy> {
        let settings = self.store.settings_for_keys(BACKUP_SETTING_KEYS)?;
        Ok(backup_policy_from_settings(&settings))
    }

    pub async fn snapshot(&self) -> Result<BackupSnapshot> {
        let guard = Arc::clone(&self.operation).lock_owned().await;
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut cache = guard;
            Ok(BackupSnapshot {
                directory: manager.backup_dir().display().to_string(),
                directory_editable: manager.backup_dir_editable(),
                policy: manager.policy()?,
                backups: manager.list_locked(&mut cache)?,
            })
        })
        .await
        .context("backup snapshot task failed")?
    }

    pub async fn update_policy(
        &self,
        policy: &BackupPolicy,
        directory: Option<&str>,
    ) -> Result<BackupSnapshot> {
        if policy.interval_hours < 1 {
            bail!("backup interval must be at least 1 hour");
        }
        if policy.retention_days < 0 {
            bail!("backup retention days must not be negative");
        }

        let guard = Arc::clone(&self.operation).lock_owned().await;
        let manager = self.clone();
        let policy = policy.clone();
        let directory = directory.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let mut cache = guard;
            let mut updates = BTreeMap::from([
                (
                    "BACKUP_ENABLED".to_string(),
                    if policy.enabled { "Y" } else { "N" }.to_string(),
                ),
                (
                    "BACKUP_INTERVAL_HOURS".to_string(),
                    policy.interval_hours.to_string(),
                ),
                (
                    "BACKUP_KEEP_COUNT".to_string(),
                    policy.keep_count.to_string(),
                ),
                (
                    "BACKUP_RETENTION_DAYS".to_string(),
                    policy.retention_days.to_string(),
                ),
            ]);

            if let Some(directory) = directory.as_deref() {
                if !manager.backup_dir_editable() {
                    bail!("backup directory is controlled by STREAM_ARCHIVE_BACKUP_DIR");
                }
                updates.insert("BACKUP_DIR".into(), directory.trim().to_string());
            }

            // Reuse canonical settings validation, including numeric ranges and
            // writable-directory checks.
            validate_setting_updates(&updates)?;
            manager.store.sync_settings(&updates, "native-backup")?;
            manager.ensure_policy_defaults()?;
            Ok(BackupSnapshot {
                directory: manager.backup_dir().display().to_string(),
                directory_editable: manager.backup_dir_editable(),
                policy: manager.policy()?,
                backups: manager.list_locked(&mut cache)?,
            })
        })
        .await
        .context("backup policy update task failed")?
    }

    pub async fn create_manual(&self) -> Result<BackupInfo> {
        let guard = Arc::clone(&self.operation).lock_owned().await;
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            manager.create_locked("manual")
        })
        .await
        .context("manual backup task failed")?
    }

    async fn create_auto_if_due(&self) -> Result<Option<BackupInfo>> {
        let guard = Arc::clone(&self.operation).lock_owned().await;
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut cache = guard;
            let policy = manager.policy()?;
            if !policy.enabled {
                return Ok(None);
            }
            let backups = manager.list_locked(&mut cache)?;
            let newest_auto = backups
                .iter()
                .filter(|item| item.kind == "auto")
                .filter_map(|item| DateTime::parse_from_rfc3339(&item.created_at).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .max();
            let due = newest_auto
                .map(|last| {
                    Utc::now() - last >= ChronoDuration::hours(policy.interval_hours as i64)
                })
                .unwrap_or(true);
            if due {
                Ok(Some(manager.create_locked("auto")?))
            } else {
                manager.cleanup_locked(&policy)?;
                Ok(None)
            }
        })
        .await
        .context("automatic backup task failed")?
    }

    pub async fn restore(&self, file_name: &str) -> Result<RestoreOutcome> {
        let guard = Arc::clone(&self.operation).lock_owned().await;
        let manager = self.clone();
        let file_name = file_name.to_owned();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let source = manager.resolve_file(&file_name)?;
            let selected = inspect_backup(&source)?;
            if selected.integrity != "OK" {
                bail!("backup integrity check failed: {}", selected.integrity);
            }
            let safety = manager.create_locked_with_cleanup("pre_restore", false)?;
            manager.store.restore_from(&source)?;
            manager.store.ensure_schema()?;
            manager.ensure_policy_defaults()?;
            // The database is already restored. Retention failure must not invite a retry.
            let cleanup_warning = manager
                .policy()
                .and_then(|policy| manager.cleanup_locked(&policy))
                .err()
                .map(|err| format!("{err:#}"));
            Ok(RestoreOutcome {
                cleanup_warning,
                restored: selected,
                safety_backup: safety,
            })
        })
        .await
        .context("backup restore task failed")?
    }

    fn create_locked(&self, kind: &str) -> Result<BackupInfo> {
        self.create_locked_with_cleanup(kind, true)
    }

    fn create_locked_with_cleanup(&self, kind: &str, cleanup: bool) -> Result<BackupInfo> {
        let backup_dir = self.backup_dir();
        fs::create_dir_all(&backup_dir)?;
        let stamp = Utc::now().format("%Y%m%d_%H%M%S_%3f");
        let file_name = format!("{BACKUP_PREFIX}{kind}_{stamp}.db");
        let path = backup_dir.join(&file_name);
        self.store.backup_to(&path)?;
        let finalize: Result<(String, u64, BackupMetadata)> = (|| {
            verify_sqlite(&path)?;
            let sha256 = sha256_file(&path)?;
            let size_bytes = fs::metadata(&path)?.len();
            let metadata = BackupMetadata {
                version: 1,
                created_at: Utc::now().to_rfc3339(),
                kind: kind.to_string(),
                source: self.store.path().display().to_string(),
                sha256: sha256.clone(),
                size_bytes,
            };
            fs::write(
                path.with_extension("db.json"),
                serde_json::to_vec_pretty(&metadata)?,
            )?;
            Ok((sha256, size_bytes, metadata))
        })();
        let (sha256, size_bytes, metadata) = match finalize {
            Ok(values) => values,
            Err(err) => {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(path.with_extension("db.json"));
                return Err(err);
            }
        };
        if cleanup {
            let policy = self.policy()?;
            let _ = self.cleanup_locked(&policy);
        }
        Ok(BackupInfo {
            file_name,
            created_at: metadata.created_at,
            kind: metadata.kind,
            size_bytes,
            sha256,
            integrity: "OK".into(),
            checked_at: Utc::now().to_rfc3339(),
        })
    }

    fn list_locked(&self, cache: &mut ListingCache) -> Result<Vec<BackupInfo>> {
        let backup_dir = self.backup_dir();
        fs::create_dir_all(&backup_dir)?;
        let mut previous = std::mem::take(cache);
        let mut items = Vec::new();
        for entry in fs::read_dir(&backup_dir)? {
            let path = entry?.path();
            if !is_backup_database_name(&path) {
                continue;
            }
            let stamp = listing_stamp(&path);
            if let Some(hit) = previous.remove(&path)
                && Some(hit.stamp) == stamp
                && hit.checked.elapsed() < AUTO_CHECK_INTERVAL
            {
                items.push(hit.info.clone());
                cache.insert(path, hit);
                continue;
            }
            let Ok(info) = inspect_backup(&path) else {
                continue;
            };
            if let Some(stamp) = stamp
                && info.integrity == "OK"
                && listing_stamp(&path) == Some(stamp)
            {
                cache.insert(
                    path,
                    CachedInspection {
                        stamp,
                        checked: Instant::now(),
                        info: info.clone(),
                    },
                );
            }
            items.push(info);
        }
        items.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.file_name.cmp(&a.file_name))
        });
        Ok(items)
    }

    fn cleanup_locked(&self, policy: &BackupPolicy) -> Result<usize> {
        let backup_dir = self.backup_dir();
        fs::create_dir_all(&backup_dir)?;
        let mut files = Vec::new();
        for entry in fs::read_dir(&backup_dir)? {
            let entry = entry?;
            let path = entry.path();
            if is_backup_database_name(&path)
                && entry.file_type()?.is_file()
                && path.with_extension("db.json").is_file()
            {
                files.push((entry.metadata()?.modified()?, path));
            }
        }
        files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        let now = SystemTime::now();
        let check_count = policy.keep_count > 0 && files.len() > policy.keep_count;
        let mut owned = 0;
        let mut removed = 0;
        for (modified, path) in files {
            let too_old = policy.retention_days > 0
                && now
                    .duration_since(modified)
                    .is_ok_and(|age| age.as_secs() > policy.retention_days as u64 * 86_400);
            if (!check_count && !too_old) || !is_owned_backup(&path) {
                continue;
            }
            owned += 1;
            if too_old || (check_count && owned > policy.keep_count) {
                fs::remove_file(&path).context("failed to remove expired backup")?;
                fs::remove_file(path.with_extension("db.json"))
                    .context("failed to remove backup metadata")?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn resolve_file(&self, file_name: &str) -> Result<PathBuf> {
        let trimmed = file_name.trim();
        if trimmed.is_empty()
            || !trimmed.starts_with(BACKUP_PREFIX)
            || !trimmed.ends_with(".db")
            || Path::new(trimmed)
                .file_name()
                .and_then(|value| value.to_str())
                != Some(trimmed)
        {
            bail!("invalid backup file name");
        }
        let path = self.backup_dir().join(trimmed);
        if !path.is_file() {
            bail!("backup not found: {trimmed}");
        }
        Ok(path)
    }
}

pub(crate) async fn run_auto_backup(
    manager: BackupManager,
    logs: LogBuffer,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::select! {
        biased;
        _ = crate::background_tasks::stopped(&mut stop) => return,
        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
    }
    loop {
        // Cancellation can interrupt waiting for the operation lock. Once the
        // synchronous SQLite backup starts, its transaction/cleanup completes.
        let result = tokio::select! {
            biased;
            _ = crate::background_tasks::stopped(&mut stop) => break,
            result = manager.create_auto_if_due() => result,
        };
        match result {
            Ok(Some(item)) => {
                logs.push(format!(
                    "[BACKUP] automatic backup created file={} size={} sha256={}",
                    item.file_name, item.size_bytes, item.sha256
                ))
                .await;
            }
            Ok(None) => {}
            Err(error) => {
                logs.push(format!("[BACKUP:WARN] automatic backup failed: {error:#}"))
                    .await;
            }
        }
        tokio::select! {
            biased;
            _ = crate::background_tasks::stopped(&mut stop) => break,
            _ = tokio::time::sleep(AUTO_CHECK_INTERVAL) => {}
        }
    }
}

fn is_backup_database_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| name.starts_with(BACKUP_PREFIX) && name.ends_with(".db"))
}

fn is_owned_backup(path: &Path) -> bool {
    if !is_backup_database_name(path) || !path.with_extension("db.json").is_file() {
        return false;
    }
    inspect_backup(path)
        .map(|info| info.integrity == "OK")
        .unwrap_or(false)
}

pub fn resolve_backup_dir(backend_dir: &Path) -> Result<PathBuf> {
    if let Ok(value) = env::var("STREAM_ARCHIVE_BACKUP_DIR")
        && !value.trim().is_empty()
    {
        return Ok(PathBuf::from(value));
    }
    let app_root = backend_dir.parent().unwrap_or(backend_dir);
    let parent = app_root.parent().unwrap_or(app_root);
    Ok(parent.join("stream-archive-backups"))
}

fn inspect_backup(path: &Path) -> Result<BackupInfo> {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .context("invalid backup file name")?
        .to_string();
    let metadata_path = path.with_extension("db.json");
    let metadata = fs::read(&metadata_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<BackupMetadata>(&bytes).ok());
    let size_bytes = fs::metadata(path)?.len();
    let actual_sha = sha256_file(path)?;
    let db_ok = verify_sqlite(path).is_ok();
    let integrity = match &metadata {
        Some(_) if !db_ok => "INVALID_SQLITE",
        Some(meta)
            if meta.sha256.eq_ignore_ascii_case(&actual_sha) && meta.size_bytes == size_bytes =>
        {
            "OK"
        }
        Some(_) => "HASH_MISMATCH",
        None if db_ok => "NO_METADATA",
        None => "INVALID_SQLITE",
    }
    .to_string();
    let created_at = metadata
        .as_ref()
        .map(|metadata| metadata.created_at.clone())
        .unwrap_or_else(|| {
            fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| Utc::now())
                .to_rfc3339()
        });
    let kind = metadata
        .as_ref()
        .map(|metadata| metadata.kind.clone())
        .unwrap_or_else(|| infer_kind(&file_name));
    Ok(BackupInfo {
        file_name,
        created_at,
        kind,
        size_bytes,
        sha256: actual_sha,
        integrity,
        checked_at: Utc::now().to_rfc3339(),
    })
}

fn infer_kind(file_name: &str) -> String {
    for kind in ["manual", "auto", "pre_restore"] {
        if file_name.contains(&format!("_{kind}_")) {
            return kind.into();
        }
    }
    "unknown".into()
}

fn verify_sqlite(path: &Path) -> Result<()> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let result: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if !result.eq_ignore_ascii_case("ok") {
        bail!("SQLite quick_check: {result}");
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn backup_directory_from_settings(
    default_backup_dir: &Path,
    env_override: bool,
    settings: &BTreeMap<String, String>,
) -> PathBuf {
    if !env_override && let Some(value) = settings.get("BACKUP_DIR") {
        let value = value.trim();
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    default_backup_dir.to_path_buf()
}

fn backup_policy_from_settings(settings: &BTreeMap<String, String>) -> BackupPolicy {
    let enabled = settings
        .get("BACKUP_ENABLED")
        .map(String::as_str)
        .unwrap_or("Y")
        .eq_ignore_ascii_case("Y");
    let interval_hours = parse_u64(
        settings.get("BACKUP_INTERVAL_HOURS").cloned(),
        DEFAULT_INTERVAL_HOURS,
    )
    .max(1);
    let keep_count = parse_u64(
        settings.get("BACKUP_KEEP_COUNT").cloned(),
        DEFAULT_KEEP_COUNT as u64,
    ) as usize;
    let retention_days = parse_i64(
        settings.get("BACKUP_RETENTION_DAYS").cloned(),
        DEFAULT_RETENTION_DAYS,
    )
    .max(0);
    BackupPolicy {
        enabled,
        interval_hours,
        keep_count,
        retention_days,
    }
}

fn parse_u64(value: Option<String>, default: u64) -> u64 {
    value
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn parse_i64(value: Option<String>, default: i64) -> i64 {
    value
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, Store) {
        let dir = tempdir().unwrap();
        let app = dir.path().join("stream-archive");
        let backend = app.join("backend");
        fs::create_dir_all(&backend).unwrap();
        let store = Store::open(app.join("data").join("stream-archive.db")).unwrap();
        (dir, app, backend, store)
    }

    #[test]
    fn backup_directory_is_sibling_of_application_root() {
        let (dir, _app, backend, _store) = setup();
        let resolved = resolve_backup_dir(&backend).unwrap();
        assert_eq!(resolved, dir.path().join("stream-archive-backups"));
    }

    #[test]
    fn default_backup_retention_is_three_days() {
        let (_dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store, &backend).unwrap();
        assert_eq!(manager.policy().unwrap().retention_days, 3);
    }

    #[test]
    fn preflight_state_reuses_backup_policy_and_directory_rules() {
        let (dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store.clone(), &backend).unwrap();
        let configured = dir.path().join("preflight-backups");
        store
            .sync_settings(
                &BTreeMap::from([
                    ("BACKUP_DIR".into(), configured.display().to_string()),
                    ("BACKUP_INTERVAL_HOURS".into(), "12".into()),
                    ("BACKUP_KEEP_COUNT".into(), "7".into()),
                    ("BACKUP_RETENTION_DAYS".into(), "9".into()),
                ]),
                "test",
            )
            .unwrap();
        let settings = store.settings_for_keys(BACKUP_SETTING_KEYS).unwrap();
        let preflight = BackupManager::preflight_state(&backend, &settings).unwrap();

        assert_eq!(preflight.directory, manager.backup_dir());
        assert_eq!(preflight.policy, manager.policy().unwrap());
    }

    #[test]
    fn persisted_backup_directory_updates_without_restart() {
        let (dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store.clone(), &backend).unwrap();
        let first = dir.path().join("backup-a");
        let second = dir.path().join("backup-b");
        store
            .sync_settings(
                &BTreeMap::from([("BACKUP_DIR".into(), first.display().to_string())]),
                "test",
            )
            .unwrap();
        assert_eq!(manager.backup_dir(), first);
        store
            .sync_settings(
                &BTreeMap::from([("BACKUP_DIR".into(), second.display().to_string())]),
                "test",
            )
            .unwrap();
        assert_eq!(manager.backup_dir(), second);
    }

    #[tokio::test]
    async fn listing_reuses_only_unchanged_checks_and_restore_verifies_again() {
        let (_dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store, &backend).unwrap();
        let backup = manager.create_manual().await.unwrap();
        let path = manager.backup_dir().join(&backup.file_name);
        let first = manager.snapshot().await.unwrap();
        assert_eq!(manager.operation.lock().await.len(), 1);
        assert_eq!(first.backups, manager.snapshot().await.unwrap().backups);

        let sidecar = path.with_extension("db.json");
        let original = fs::read(&sidecar).unwrap();
        fs::write(&sidecar, b"{}").unwrap();
        assert!(manager.restore(&backup.file_name).await.is_err());
        let changed = manager.snapshot().await.unwrap();
        assert_eq!(changed.backups[0].integrity, "NO_METADATA");
        fs::write(sidecar, original).unwrap();
        assert_eq!(manager.snapshot().await.unwrap().backups[0].integrity, "OK");
        fs::write(path, b"invalid database").unwrap();
        let corrupt = manager.snapshot().await.unwrap();
        assert_eq!(corrupt.backups[0].integrity, "INVALID_SQLITE");
    }

    #[tokio::test]
    async fn restored_directory_unavailable_reports_cleanup_warning() {
        let (dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store.clone(), &backend).unwrap();
        let old = dir.path().join("previous");
        let new = dir.path().join("current");
        let set_dir = |path: &Path| {
            store
                .sync_settings(
                    &BTreeMap::from([("BACKUP_DIR".into(), path.display().to_string())]),
                    "test",
                )
                .unwrap();
        };
        set_dir(&old);
        let backup = manager.create_manual().await.unwrap();
        set_dir(&new);
        fs::rename(&old, &new).unwrap();
        fs::write(&old, b"not a directory").unwrap();

        let outcome = manager.restore(&backup.file_name).await.unwrap();
        assert_eq!(manager.backup_dir(), old);
        assert!(outcome.cleanup_warning.is_some());
        assert!(new.join(outcome.safety_backup.file_name).is_file());
    }

    #[test]
    fn online_backup_round_trip_restores_database_and_creates_safety_copy() {
        let (_dir, _app, backend, store) = setup();
        store
            .sync_settings(&BTreeMap::from([("TEST".into(), "before".into())]), "test")
            .unwrap();
        let manager = BackupManager::open(store.clone(), &backend).unwrap();
        store
            .sync_settings(
                &BTreeMap::from([("BACKUP_KEEP_COUNT".into(), "10".into())]),
                "test",
            )
            .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let backup = runtime.block_on(manager.create_manual()).unwrap();
        store
            .sync_settings(&BTreeMap::from([("TEST".into(), "after".into())]), "test")
            .unwrap();
        let outcome = runtime
            .block_on(manager.restore(&backup.file_name))
            .unwrap();
        assert_eq!(
            store.setting_value("TEST").unwrap().as_deref(),
            Some("before")
        );
        assert!(outcome.cleanup_warning.is_none());
        assert_eq!(outcome.restored.file_name, backup.file_name);
        assert_eq!(outcome.safety_backup.kind, "pre_restore");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn managed_restore_keeps_current_kick_reference_and_safety_backup() {
        let (_dir, _app, backend, store) = setup();
        let old = "native-secret:v1:123e4567-e89b-12d3-a456-426614174000";
        let new = "native-secret:v1:123e4567-e89b-12d3-a456-426614174001";
        store
            .sync_settings(
                &BTreeMap::from([
                    ("KICK_SESSION_TOKEN".into(), old.into()),
                    ("TEST".into(), "backup-data".into()),
                ]),
                "test",
            )
            .unwrap();
        let manager = BackupManager::open(store.clone(), &backend).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let backup = runtime.block_on(manager.create_manual()).unwrap();
        store
            .sync_settings(
                &BTreeMap::from([
                    ("KICK_SESSION_TOKEN".into(), new.into()),
                    ("TEST".into(), "current-data".into()),
                ]),
                "test",
            )
            .unwrap();
        let outcome = runtime
            .block_on(manager.restore(&backup.file_name))
            .unwrap();
        assert_eq!(
            store
                .setting_value("KICK_SESSION_TOKEN")
                .unwrap()
                .as_deref(),
            Some(new)
        );
        assert_eq!(
            store.setting_value("TEST").unwrap().as_deref(),
            Some("backup-data")
        );
        let safety = rusqlite::Connection::open_with_flags(
            manager.backup_dir().join(&outcome.safety_backup.file_name),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let safety_token: String = safety
            .query_row(
                "SELECT value FROM settings WHERE key='KICK_SESSION_TOKEN'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(safety_token, new);
        assert_eq!(
            inspect_backup(&manager.backup_dir().join(&backup.file_name))
                .unwrap()
                .sha256,
            backup.sha256
        );
    }

    #[test]
    fn retention_does_not_delete_unowned_databases() {
        let (_dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store, &backend).unwrap();
        std::fs::create_dir_all(manager.backup_dir()).unwrap();
        let unrelated = manager.backup_dir().join("other-application.db");
        rusqlite::Connection::open(&unrelated).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(manager.create_manual()).unwrap();
        let policy = BackupPolicy {
            enabled: true,
            interval_hours: 24,
            keep_count: 1,
            retention_days: 1,
        };
        manager.cleanup_locked(&policy).unwrap();
        assert!(unrelated.is_file());
    }

    #[test]
    fn policy_validation_rejects_zero_interval() {
        let (_dir, _app, backend, store) = setup();
        let manager = BackupManager::open(store, &backend).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let policy = BackupPolicy {
            enabled: true,
            interval_hours: 0,
            keep_count: 10,
            retention_days: 3,
        };
        assert!(
            runtime
                .block_on(manager.update_policy(&policy, None))
                .is_err()
        );
    }
}
