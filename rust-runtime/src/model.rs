use crate::support::platform::PlatformId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_channel_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    #[serde(default)]
    pub platform: PlatformId,
    #[serde(default = "default_channel_enabled")]
    pub enabled: bool,
    pub name: String,
    pub account: String,
    #[serde(default)]
    pub outdir: String,
    /// Optional per-channel Streamlink quality expression (empty = inherit global QUALITY).
    #[serde(default)]
    pub quality_override: String,
    /// Optional per-channel LIVE auto-remux override: "", "OFF", "MP4", or "MKV".
    #[serde(default)]
    pub remux_override: String,
    /// Suppress desktop tray and webhook notifications for this channel.
    #[serde(default)]
    pub mute_notifications: bool,
    /// Short free-form memo or tags for filtering and organization.
    #[serde(default)]
    pub notes: String,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            platform: PlatformId::default(),
            enabled: true,
            name: String::new(),
            account: String::new(),
            outdir: String::new(),
            quality_override: String::new(),
            remux_override: String::new(),
            mute_notifications: false,
            notes: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ChannelRuntimeStatus {
    /// Public LIVE snapshot metadata only; never persisted in SQLite or backups.
    pub thumbnail_url: Option<String>,
    pub completed_broadcast_id: Option<String>,
    pub completion_revision: u64,
    pub platform: PlatformId,
    pub account: String,
    pub name: String,
    pub status: String,
    pub bno: Option<String>,
    pub title: Option<String>,
    pub file: Option<String>,
    pub output_dir: Option<String>,
    pub size_bytes: u64,
    pub started_at: Option<String>,
    pub suppressed: bool,
    pub detail: Option<String>,
    #[serde(default)]
    pub mute_notifications: bool,
    #[serde(default)]
    pub notes: String,
}

impl ChannelRuntimeStatus {
    /// Preview metadata is current only for a known broadcast. A failed probe may
    /// retain recording ownership; don't mistake that for a failed recorder.
    pub fn has_current_live_thumbnail(&self) -> bool {
        self.bno.is_some()
            && self.thumbnail_url.is_some()
            && !matches!(
                self.status.as_str(),
                "OFFLINE" | "DISABLED" | "WATCHER_STOPPED"
            )
            && (!matches!(self.status.as_str(), "ERROR" | "AUTH") || self.file.is_some())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeWatcherStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub last_exit_code: Option<i32>,
    pub engine: &'static str,
    pub started_at: Option<String>,
    pub channel_count: usize,
    pub recording_count: usize,
    pub offline_count: usize,
    pub error_count: usize,
    pub channels: Vec<ChannelRuntimeStatus>,
}

impl Default for NativeWatcherStatus {
    fn default() -> Self {
        Self {
            running: false,
            pid: None,
            last_exit_code: None,
            engine: "rust-native",
            started_at: None,
            channel_count: 0,
            recording_count: 0,
            offline_count: 0,
            error_count: 0,
            channels: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusResponse {
    pub watcher: NativeWatcherStatus,
    pub backend_dir: String,
    pub bind: String,
    pub phase: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsResponse {
    pub values: BTreeMap<String, String>,
    pub hidden_keys: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsResponse {
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelLookupResponse {
    pub account: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LiveHistoryItem {
    pub platform: PlatformId,
    pub id: String,
    pub account: String,
    pub channel_name: String,
    pub bno: Option<String>,
    pub title: Option<String>,
    pub file_path: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_seconds: i64,
    pub size_bytes: u64,
    pub reason: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodHistoryItem {
    pub platform: PlatformId,
    pub id: String,
    pub kind: String,
    pub vod_url: String,
    pub title: String,
    pub streamer: String,
    pub part_count: usize,
    pub state: String,
    pub output_file: Option<String>,
    pub message: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct HistoryResponse {
    pub live: Vec<LiveHistoryItem>,
    pub vod: Vec<VodHistoryItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VodAnalyzeRequest {
    pub vod_url: String,
    #[serde(default = "default_cookie_mode")]
    pub cookie_mode: String,
    #[serde(default)]
    pub cookie_file: String,
    #[serde(default = "default_browser")]
    pub browser_name: String,
    #[serde(default)]
    pub yt_dlp_path: String,
    #[serde(default)]
    pub ffmpeg_path: String,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VodDownloadRequest {
    pub vod_url: String,
    pub output_directory: String,
    #[serde(default)]
    pub parts: Vec<usize>,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default = "default_true")]
    pub merge: bool,
    #[serde(default = "default_cookie_mode")]
    pub cookie_mode: String,
    #[serde(default)]
    pub cookie_file: String,
    #[serde(default = "default_browser")]
    pub browser_name: String,
    #[serde(default)]
    pub yt_dlp_path: String,
    #[serde(default)]
    pub ffmpeg_path: String,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

fn default_cookie_mode() -> String {
    "SOOP_LOGIN".to_string()
}
fn default_browser() -> String {
    "firefox".to_string()
}
fn default_quality() -> String {
    "best".to_string()
}
fn default_max_retries() -> u32 {
    5
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodQualityOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodPartInfo {
    pub part: usize,
    pub duration_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodAnalysisView {
    pub vod_url: String,
    pub thumbnail_url: Option<String>,
    pub title: String,
    pub streamer: String,
    pub streamer_id: String,
    pub part_count: usize,
    pub qualities: Vec<VodQualityOption>,
    pub parts: Vec<VodPartInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VodJobStatus {
    pub platform: PlatformId,
    pub state: String,
    pub running: bool,
    pub job_id: Option<String>,
    pub message: String,
    pub current_part: usize,
    pub part_count: usize,
    pub published_parts: usize,
    pub percent: f64,
    pub output_file: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub analysis: Option<VodAnalysisView>,
}

impl Default for VodJobStatus {
    fn default() -> Self {
        Self {
            platform: PlatformId::default(),
            state: "IDLE".to_string(),
            running: false,
            job_id: None,
            message: String::new(),
            current_part: 0,
            part_count: 0,
            published_parts: 0,
            percent: 0.0,
            output_file: None,
            started_at: None,
            finished_at: None,
            analysis: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueMoveDirection {
    Top,
    Up,
    Down,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodQueueItem {
    pub platform: PlatformId,
    pub id: String,
    pub vod_url: String,
    pub output_directory: String,
    pub state: String,
    pub attempts: u32,
    pub message: String,
    pub title: String,
    pub streamer: String,
    pub current_part: usize,
    pub part_count: usize,
    pub percent: f64,
    pub output_file: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub updated_at: String,
    pub sort_order: i64,
    pub auto_retries: u32,
    pub next_retry_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodQueueSnapshot {
    pub active_id: Option<String>,
    pub queued_count: usize,
    pub paused: bool,
    pub items: Vec<VodQueueItem>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct VodBatchEnqueueResult {
    pub enqueued: usize,
    pub skipped_duplicates: usize,
    pub failures: Vec<(String, String)>,
    pub snapshot: VodQueueSnapshot,
}
