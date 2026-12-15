#[cfg(test)]
use crate::support::platform::PlatformId;
use crate::{
    backend::{HIDDEN_SETTING_KEYS, SAFE_SETTING_KEYS},
    model::Channel,
    support::platform::provider,
};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const VOD_TOOL_KEYS: &[&str] = &["YT_DLP_PATH", "FFMPEG_PATH"];
pub const MAX_CHANNEL_IMPORT_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_IMPORT_CHANNELS: usize = 2000;
const CHANNEL_EXPORT_FORMAT: &str = "stream-archive-channels";
const CHANNEL_EXPORT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelExportEnvelope {
    pub format: String,
    pub version: u32,
    pub exported_at: String,
    pub channels: Vec<Channel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelImportOutcome {
    pub added: usize,
    pub skipped_duplicates: usize,
    pub total: usize,
}

pub fn normalize_channel_fields(mut channel: Channel) -> Channel {
    channel.name = channel.name.trim().to_string();
    channel.account = channel.account.trim().to_string();
    channel.outdir = channel.outdir.trim().to_string();
    channel.quality_override = channel.quality_override.trim().to_string();
    channel.remux_override = channel.remux_override.trim().to_ascii_uppercase();
    channel.notes = channel.notes.trim().to_string();
    channel
}

pub fn serialize_channels_json(channels: &[Channel]) -> Result<String> {
    let envelope = ChannelExportEnvelope {
        format: CHANNEL_EXPORT_FORMAT.into(),
        version: CHANNEL_EXPORT_VERSION,
        exported_at: Utc::now().to_rfc3339(),
        channels: channels.to_vec(),
    };
    serde_json::to_string_pretty(&envelope).context("failed to serialize channels JSON")
}

pub fn parse_channels_json_bytes(bytes: &[u8]) -> Result<Vec<Channel>> {
    // Strip UTF-8 BOM if present (common in Windows editors).
    let raw = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let trimmed = std::str::from_utf8(raw)
        .context("채널 JSON 파일은 UTF-8 인코딩이어야 합니다.")?
        .trim();
    if trimmed.is_empty() {
        bail!("채널 JSON 파일이 비어 있습니다.");
    }
    let channels: Vec<Channel> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).context("채널 JSON 배열 형식이 올바르지 않습니다.")?
    } else {
        let envelope: ChannelExportEnvelope =
            serde_json::from_str(trimmed).context("채널 JSON 형식이 올바르지 않습니다.")?;
        if envelope.format != CHANNEL_EXPORT_FORMAT {
            bail!("지원하지 않는 채널 JSON 형식입니다: {}", envelope.format);
        }
        if envelope.version != CHANNEL_EXPORT_VERSION {
            bail!("지원하지 않는 채널 JSON 버전입니다: {}", envelope.version);
        }
        envelope.channels
    };
    if channels.len() > MAX_IMPORT_CHANNELS {
        bail!("한 번에 가져올 수 있는 채널 수({MAX_IMPORT_CHANNELS}개)를 초과했습니다.");
    }
    let normalized: Vec<Channel> = channels.into_iter().map(normalize_channel_fields).collect();
    for channel in &normalized {
        validate_channel_fields(channel)?;
    }
    Ok(normalized)
}

pub fn read_channels_json_file(path: &Path) -> Result<Vec<Channel>> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("채널 파일을 열 수 없습니다: {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("일반 JSON 파일만 가져올 수 있습니다: {}", path.display());
    }
    let file = fs::File::open(path)
        .with_context(|| format!("채널 파일을 열 수 없습니다: {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CHANNEL_IMPORT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("채널 파일을 읽을 수 없습니다: {}", path.display()))?;
    if bytes.len() as u64 > MAX_CHANNEL_IMPORT_BYTES {
        bail!("채널 JSON 파일 크기가 제한(2 MiB)을 초과했습니다.");
    }
    parse_channels_json_bytes(&bytes)
}

pub fn write_channels_json_file(path: &Path, channels: &[Channel]) -> Result<usize> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        Some(_) => Path::new("."),
        None => bail!("내보내기 대상 폴더가 올바르지 않습니다."),
    };
    if !parent.is_dir() {
        bail!(
            "내보내기 대상 폴더가 존재하지 않습니다: {}",
            parent.display()
        );
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            bail!("일반 파일 경로로만 내보낼 수 있습니다: {}", path.display());
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("내보내기 경로 확인 실패: {}", path.display()));
        }
    }
    let payload = serialize_channels_json(channels)?;
    let temp = parent.join(format!(
        ".stream-archive-channels-export-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&temp, payload.as_bytes())
        .with_context(|| format!("채널 JSON 임시 파일 쓰기 실패: {}", temp.display()))?;
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err).with_context(|| format!("채널 JSON 저장 실패: {}", path.display()));
    }
    Ok(channels.len())
}

pub fn merge_imported_channels(
    existing: &[Channel],
    imported: Vec<Channel>,
) -> Result<(Vec<Channel>, ChannelImportOutcome)> {
    let mut merged = existing.to_vec();
    let mut seen: HashSet<(crate::support::platform::PlatformId, String)> = existing
        .iter()
        .map(|ch| (ch.platform, ch.account.trim().to_ascii_lowercase()))
        .collect();
    let mut added = 0usize;
    let mut skipped_duplicates = 0usize;
    for ch in imported {
        let key = (ch.platform, ch.account.trim().to_ascii_lowercase());
        if seen.insert(key) {
            merged.push(ch);
            added += 1;
        } else {
            skipped_duplicates += 1;
        }
    }
    validate_channels(&merged)?;
    let total = merged.len();
    Ok((
        merged,
        ChannelImportOutcome {
            added,
            skipped_duplicates,
            total,
        },
    ))
}

pub fn validate_setting_updates(updates: &BTreeMap<String, String>) -> Result<()> {
    let allowed: HashSet<&str> = SAFE_SETTING_KEYS.iter().copied().collect();
    for (key, value) in updates {
        if !allowed.contains(key.as_str()) {
            bail!("setting is not editable in the Stream Archive runtime: {key}");
        }
        validate_single_line(value, 2048, &format!("setting {key}"))?;
        match key.as_str() {
            "STREAM_ARCHIVE_CLOSE_ACTION" if !matches!(value.as_str(), "EXIT" | "TRAY" | "ASK") => {
                bail!("STREAM_ARCHIVE_CLOSE_ACTION must be EXIT, TRAY or ASK");
            }
            "STREAM_ARCHIVE_DOWNLOAD_NOTIFICATIONS"
                if !matches!(value.as_str(), "true" | "false") =>
            {
                bail!("STREAM_ARCHIVE_DOWNLOAD_NOTIFICATIONS must be true or false");
            }
            "CHECK_INTERVAL" => validate_int(value, 1, 86_400, key)?,
            "CHANNEL_RELOAD_INTERVAL" => validate_int(value, 1, 3_600, key)?,
            "RECORD_RETRY_INTERVAL" => validate_int(value, 1, 3_600, key)?,
            "RECORD_STALL_TIMEOUT" => validate_int(value, 10, 86_400, key)?,
            "RECORD_MONITOR_INTERVAL" => validate_int(value, 1, 3_600, key)?,
            "WORKER_MAX_RETRY" => validate_int(value, 0, 100, key)?,
            "CONSOLE_REFRESH_INTERVAL" => validate_int(value, 1, 3_600, key)?,
            "MIN_FREE_SPACE_GB" => validate_number(value, 0.0, 1_000_000.0, key)?,
            "LOG_RETENTION_DAYS" => validate_int(value, 0, 36_500, key)?,
            "BACKUP_INTERVAL_HOURS" => validate_int(value, 1, 8_760, key)?,
            "BACKUP_KEEP_COUNT" => validate_int(value, 0, 1_000, key)?,
            "BACKUP_RETENTION_DAYS" => validate_int(value, 0, 36_500, key)?,
            "CONSOLE_AUTO_FORMAT"
            | "CONSOLE_COLOR"
            | "CONSOLE_SHOW_PATH"
            | "GUI_NOTIFY_RECORD_START"
            | "GUI_NOTIFY_RECORD_FINISH"
            | "GUI_NOTIFY_WARNING"
            | "GUI_AUTO_START_WATCHER"
            | "GUI_START_MINIMIZED_TRAY"
            | "LIVE_REMUX_DELETE_SOURCE"
            | "WEBHOOK_ENABLED"
            | "WEBHOOK_NOTIFY_LIVE"
            | "WEBHOOK_NOTIFY_VOD"
            | "WEBHOOK_NOTIFY_WARNING"
            | "LOG_ENABLED"
            | "BACKUP_ENABLED" => validate_yes_no(value, key)?,
            "LIVE_AUTO_REMUX"
                if !matches!(
                    value.trim().to_ascii_uppercase().as_str(),
                    "OFF" | "MP4" | "MKV"
                ) =>
            {
                bail!("LIVE_AUTO_REMUX must be OFF, MP4 or MKV");
            }
            "TELEGRAM_CHAT_ID" => {
                crate::webhook_service::validate_telegram_chat_id(value)?;
            }
            "FILE_NAME_PATTERN"
                if !matches!(
                    value.trim().to_ascii_uppercase().as_str(),
                    "LEGACY" | "TIME_TITLE" | "BJ_TITLE" | "TITLE_NUMBER"
                ) =>
            {
                bail!("FILE_NAME_PATTERN must be LEGACY, TIME_TITLE, BJ_TITLE or TITLE_NUMBER");
            }
            "CLOUDFLARE_WORKER_URL"
                if !value.trim().is_empty() && !value.starts_with("https://") =>
            {
                bail!("CLOUDFLARE_WORKER_URL must be https://");
            }
            _ => {}
        }
    }
    if let Some(value) = updates.get("BACKUP_DIR") {
        validate_writable_backup_directory(value)?;
    }
    Ok(())
}

pub fn validate_secret_updates(updates: &BTreeMap<String, String>) -> Result<()> {
    for (key, value) in updates {
        if !HIDDEN_SETTING_KEYS.contains(&key.as_str()) {
            bail!("unsupported secret key: {key}");
        }
        validate_single_line(value, 16_384, &format!("secret {key}"))?;
        match key.as_str() {
            "DISCORD_WEBHOOK_URL" => {
                crate::webhook_service::validate_discord_webhook_url(value)?;
            }
            "TELEGRAM_BOT_TOKEN" => {
                crate::webhook_service::validate_telegram_bot_token(value)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_channel_fields(channel: &Channel) -> Result<()> {
    validate_single_line(&channel.name, 200, "channel name")?;
    validate_single_line(&channel.account, 200, "channel account")?;
    validate_single_line(&channel.outdir, 2048, "channel output directory")?;
    validate_single_line(&channel.quality_override, 64, "channel quality override")?;
    validate_single_line(&channel.remux_override, 16, "channel remux override")?;
    validate_single_line(&channel.notes, 200, "channel notes")?;
    if channel.name.trim().is_empty() {
        bail!("channel name cannot be empty");
    }
    if channel.account.trim().is_empty() {
        bail!("channel account cannot be empty");
    }
    provider(channel.platform)
        .validate_account(channel.account.trim())
        .with_context(|| {
            format!(
                "invalid {} channel account: {}",
                channel.platform,
                channel.account.trim()
            )
        })?;
    let quality = channel.quality_override.trim();
    if !quality.is_empty() && (quality.starts_with('-') || quality.chars().any(char::is_whitespace))
    {
        bail!("channel quality override must not start with '-' or contain whitespace");
    }
    if !matches!(
        channel.remux_override.trim().to_ascii_uppercase().as_str(),
        "" | "OFF" | "MP4" | "MKV"
    ) {
        bail!("channel remux override must be empty, OFF, MP4 or MKV");
    }
    for (label, value) in [
        ("channel name", channel.name.as_str()),
        ("channel account", channel.account.as_str()),
        ("channel output directory", channel.outdir.as_str()),
        (
            "channel quality override",
            channel.quality_override.as_str(),
        ),
        ("channel notes", channel.notes.as_str()),
    ] {
        if value.contains('|') {
            bail!("{label} cannot contain '|'");
        }
    }
    Ok(())
}

pub fn validate_channels(channels: &[Channel]) -> Result<()> {
    let mut identities = HashSet::new();
    for channel in channels {
        validate_channel_fields(channel)?;
        let identity = (
            channel.platform,
            channel.account.trim().to_ascii_lowercase(),
        );
        if !identities.insert(identity) {
            bail!(
                "duplicate channel identity: {}/{}",
                channel.platform,
                channel.account
            );
        }
    }
    Ok(())
}

pub fn validate_vod_tool_updates(updates: &BTreeMap<String, String>) -> Result<()> {
    for (key, value) in updates {
        if !VOD_TOOL_KEYS.contains(&key.as_str()) {
            bail!("unsupported VOD tool setting: {key}");
        }
        validate_single_line(value, 2048, &format!("VOD tool path {key}"))?;
    }
    Ok(())
}

pub fn apply_vod_tool_defaults(
    values: &BTreeMap<String, String>,
    yt_dlp: &mut String,
    ffmpeg: &mut String,
) {
    if yt_dlp.trim().is_empty() {
        *yt_dlp = values.get("YT_DLP_PATH").cloned().unwrap_or_default();
    }
    if ffmpeg.trim().is_empty() {
        *ffmpeg = values.get("FFMPEG_PATH").cloned().unwrap_or_default();
    }
}

fn validate_single_line(value: &str, max_len: usize, label: &str) -> Result<()> {
    if value.len() > max_len {
        bail!("{label} is too long");
    }
    if value.contains('\r') || value.contains('\n') || value.contains('\0') {
        bail!("{label} must be a single line");
    }
    Ok(())
}

fn validate_writable_backup_directory(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(());
    }
    let path = PathBuf::from(value);
    if path.exists() && !path.is_dir() {
        bail!("BACKUP_DIR must be a directory: {}", path.display());
    }
    fs::create_dir_all(&path)
        .with_context(|| format!("BACKUP_DIR cannot be created: {}", path.display()))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe = path.join(format!(
        ".stream-archive-write-test-{}-{nonce}",
        std::process::id()
    ));
    fs::write(&probe, b"")
        .with_context(|| format!("BACKUP_DIR is not writable: {}", path.display()))?;
    fs::remove_file(&probe)
        .with_context(|| format!("BACKUP_DIR write test cleanup failed: {}", probe.display()))?;
    Ok(())
}

fn validate_int(value: &str, min: u64, max: u64, key: &str) -> Result<()> {
    let parsed: u64 = value
        .parse()
        .with_context(|| format!("{key} must be an integer"))?;
    if !(min..=max).contains(&parsed) {
        bail!("{key} must be between {min} and {max}");
    }
    Ok(())
}

fn validate_number(value: &str, min: f64, max: f64, key: &str) -> Result<()> {
    let parsed: f64 = value
        .parse()
        .with_context(|| format!("{key} must be numeric"))?;
    if !parsed.is_finite() || parsed < min || parsed > max {
        bail!("{key} must be between {min} and {max}");
    }
    Ok(())
}

fn validate_yes_no(value: &str, key: &str) -> Result<()> {
    if !matches!(value.to_ascii_uppercase().as_str(), "Y" | "N") {
        bail!("{key} must be Y or N");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rejects_duplicate_channel_accounts_case_insensitively() {
        let channels = vec![
            Channel {
                platform: PlatformId::Soop,
                name: "A".into(),
                account: "User".into(),
                ..Default::default()
            },
            Channel {
                platform: PlatformId::Soop,
                name: "B".into(),
                account: "user".into(),
                ..Default::default()
            },
        ];
        assert!(validate_channels(&channels).is_err());
    }

    #[test]
    fn same_account_text_is_allowed_on_different_platforms() {
        let channels = vec![
            Channel {
                platform: PlatformId::Soop,
                name: "SOOP".into(),
                account: "0123456789abcdef0123456789abcdef".into(),
                ..Default::default()
            },
            Channel {
                platform: PlatformId::Chzzk,
                name: "CHZZK".into(),
                account: "0123456789abcdef0123456789abcdef".into(),
                ..Default::default()
            },
        ];
        assert!(validate_channels(&channels).is_ok());
    }

    #[test]
    fn rejects_invalid_chzzk_channel_id_on_save() {
        let channels = vec![Channel {
            platform: PlatformId::Chzzk,
            name: "CHZZK".into(),
            account: "not-a-channel-id".into(),
            ..Default::default()
        }];
        assert!(validate_channels(&channels).is_err());
    }

    #[test]
    fn channel_overrides_validate_and_json_round_trip_merges_without_overwriting() {
        let bad_flag = Channel {
            platform: PlatformId::Soop,
            name: "Flag".into(),
            account: "acc".into(),
            quality_override: "--http-proxy=http://127.0.0.1".into(),
            ..Default::default()
        };
        assert!(validate_channels(&[bad_flag]).is_err());

        let bad_remux = Channel {
            platform: PlatformId::Soop,
            name: "Remux".into(),
            account: "acc".into(),
            remux_override: "AVI".into(),
            ..Default::default()
        };
        assert!(validate_channels(&[bad_remux]).is_err());

        let existing = vec![Channel {
            platform: PlatformId::Soop,
            name: "Existing".into(),
            account: "alpha".into(),
            outdir: "D:\\Existing".into(),
            quality_override: "720p60".into(),
            remux_override: "MP4".into(),
            mute_notifications: true,
            notes: "메인".into(),
            ..Default::default()
        }];
        let dir = tempdir().unwrap();
        let file = dir.path().join("channels.json");
        let export_list = vec![
            Channel {
                platform: PlatformId::Soop,
                name: "Duplicate Override".into(),
                account: "ALPHA".into(),
                outdir: "D:\\ShouldNotOverwrite".into(),
                ..Default::default()
            },
            Channel {
                platform: PlatformId::Kick,
                name: "New Kick".into(),
                account: "beta_kick".into(),
                quality_override: "1080p60".into(),
                remux_override: "mkv".into(),
                mute_notifications: true,
                notes: "해외".into(),
                ..Default::default()
            },
        ];
        assert_eq!(write_channels_json_file(&file, &export_list).unwrap(), 2);
        // Re-exporting over an existing file overwrites atomically.
        assert_eq!(write_channels_json_file(&file, &export_list).unwrap(), 2);
        let parsed = read_channels_json_file(&file).unwrap();
        assert_eq!(parsed[1].remux_override, "MKV");
        let (merged, outcome) = merge_imported_channels(&existing, parsed).unwrap();
        assert_eq!(outcome.added, 1);
        assert_eq!(outcome.skipped_duplicates, 1);
        assert_eq!(outcome.total, 2);
        assert_eq!(merged[0].outdir, "D:\\Existing");
        assert_eq!(merged[1].account, "beta_kick");
        assert!(merged[1].mute_notifications);

        // Bare JSON array with UTF-8 BOM and intra-file case-only duplicate is accepted and deduplicated on merge.
        let mut bom_json = vec![0xEF, 0xBB, 0xBF];
        bom_json.extend_from_slice(
            br#"[{"platform":"KICK","account":"bare1","name":"Bare"},{"platform":"KICK","account":"BARE1","name":"Bare Dup"},{"platform":"KICK","account":"bare2","name":"Bare 2"}]"#,
        );
        let bare = parse_channels_json_bytes(&bom_json).unwrap();
        assert_eq!(bare.len(), 3);
        assert!(bare[0].enabled);
        let (deduped, dedup_outcome) = merge_imported_channels(&existing, bare).unwrap();
        assert_eq!(dedup_outcome.added, 2);
        assert_eq!(dedup_outcome.skipped_duplicates, 1);
        assert_eq!(dedup_outcome.total, 3);
        assert_eq!(deduped[1].account, "bare1");
        assert_eq!(deduped[2].account, "bare2");
    }

    #[test]
    fn legacy_channel_json_defaults_to_soop() {
        let channel: Channel = serde_json::from_str(
            r#"{"enabled":true,"name":"Legacy","account":"legacy","outdir":""}"#,
        )
        .unwrap();
        assert_eq!(channel.platform, PlatformId::Soop);
    }

    #[test]
    fn accepts_fractional_min_free_space() {
        let updates = BTreeMap::from([("MIN_FREE_SPACE_GB".into(), "1.5".into())]);
        assert!(validate_setting_updates(&updates).is_ok());
    }

    #[test]
    fn backup_directory_must_be_creatable_and_writable() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nested").join("backups");
        let updates = BTreeMap::from([("BACKUP_DIR".into(), target.display().to_string())]);
        assert!(validate_setting_updates(&updates).is_ok());
        assert!(target.is_dir());
    }

    #[test]
    fn backup_directory_rejects_existing_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("not-a-directory");
        fs::write(&target, b"file").unwrap();
        let updates = BTreeMap::from([("BACKUP_DIR".into(), target.display().to_string())]);
        assert!(validate_setting_updates(&updates).is_err());
    }
}
