use stream_archive_server::{
    model::{VodQueueItem, VodQueueSnapshot},
    queue_service::{MAX_AUTO_RETRIES, seconds_until_retry},
};

#[derive(Debug, Clone, PartialEq)]
pub struct QueueView {
    pub active: String,
    pub queued: String,
    pub completed: String,
    pub failed: String,
    pub paused: bool,
    pub rows: Vec<QueueRowView>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueueRowView {
    pub id: String,
    pub platform: String,
    pub title: String,
    pub streamer: String,
    pub url: String,
    pub state: String,
    pub state_label: String,
    pub state_tone: String,
    pub attempts: String,
    pub message: String,
    pub percent: f32,
    pub percent_label: String,
    pub part_progress: String,
    pub output_directory: String,
    pub output_file: String,
    pub created_at: String,
    pub started_at: String,
    pub finished_at: String,
    pub can_cancel: bool,
    pub can_retry: bool,
    pub can_remove: bool,
    pub queue_position: Option<usize>,
    pub can_move_up: bool,
    pub can_move_down: bool,
    pub waiting_auto_retry: bool,
    pub auto_retry_label: String,
}

pub fn view(snapshot: VodQueueSnapshot) -> QueueView {
    let active = snapshot
        .items
        .iter()
        .filter(|item| matches!(item.state.as_str(), "STARTING" | "RUNNING" | "CANCELLING"))
        .count();
    let queued = snapshot
        .items
        .iter()
        .filter(|item| item.state == "QUEUED")
        .count();
    let completed = snapshot
        .items
        .iter()
        .filter(|item| item.state == "COMPLETED")
        .count();
    let failed = snapshot
        .items
        .iter()
        .filter(|item| matches!(item.state.as_str(), "FAILED" | "INTERRUPTED"))
        .count();
    let mut queued_pos = 0usize;
    let rows = snapshot
        .items
        .into_iter()
        .map(|item| {
            let rank = if item.state.eq_ignore_ascii_case("QUEUED") {
                let current = queued_pos;
                queued_pos += 1;
                Some((current, queued))
            } else {
                None
            };
            row(item, rank)
        })
        .collect();
    QueueView {
        active: active.to_string(),
        queued: queued.to_string(),
        completed: completed.to_string(),
        failed: failed.to_string(),
        paused: snapshot.paused,
        rows,
    }
}

fn row(item: VodQueueItem, queued_rank: Option<(usize, usize)>) -> QueueRowView {
    let state = item.state.to_ascii_uppercase();
    let waiting_auto_retry = state == "QUEUED" && item.next_retry_at.is_some();
    let (state_label, state_tone) = if waiting_auto_retry {
        ("자동 재시도 대기".into(), "warn")
    } else {
        state_meta(&state)
    };
    let auto_retry_label = if waiting_auto_retry {
        let retry_num = item.auto_retries.max(1);
        match seconds_until_retry(item.next_retry_at.as_deref()) {
            Some(secs) if secs > 0 => {
                format!("자동 재시도 {retry_num}/{MAX_AUTO_RETRIES} · {secs}초 후")
            }
            _ => format!("자동 재시도 {retry_num}/{MAX_AUTO_RETRIES} · 곧 실행"),
        }
    } else {
        String::new()
    };
    let percent = item.percent.clamp(0.0, 100.0) as f32;
    let (queue_position, can_move_up, can_move_down) = match queued_rank {
        Some((pos, total)) => (Some(pos + 1), pos > 0, pos + 1 < total),
        None => (None, false, false),
    };
    QueueRowView {
        id: item.id,
        platform: item.platform.to_string(),
        title: if item.title.trim().is_empty() {
            "VOD 다운로드".into()
        } else {
            item.title
        },
        streamer: item.streamer,
        url: item.vod_url,
        state: state.clone(),
        state_label,
        state_tone: state_tone.into(),
        attempts: item.attempts.to_string(),
        message: item.message,
        percent,
        percent_label: format!("{percent:.1}%"),
        part_progress: if item.part_count > 0 {
            format!("PART {} / {}", item.current_part, item.part_count)
        } else {
            "PART -".into()
        },
        output_directory: item.output_directory,
        output_file: item.output_file.unwrap_or_default(),
        created_at: item.created_at,
        started_at: item.started_at.unwrap_or_else(|| "-".into()),
        finished_at: item.finished_at.unwrap_or_else(|| "-".into()),
        can_cancel: matches!(state.as_str(), "QUEUED" | "STARTING" | "RUNNING"),
        can_retry: matches!(state.as_str(), "FAILED" | "CANCELLED" | "INTERRUPTED")
            || waiting_auto_retry,
        can_remove: matches!(
            state.as_str(),
            "FAILED" | "CANCELLED" | "INTERRUPTED" | "COMPLETED"
        ),
        queue_position,
        can_move_up,
        can_move_down,
        waiting_auto_retry,
        auto_retry_label,
    }
}

fn state_meta(state: &str) -> (String, &'static str) {
    match state {
        "QUEUED" => ("대기 중".into(), "neutral"),
        "STARTING" => ("시작 중".into(), "warn"),
        "RUNNING" => ("진행 중".into(), "ok"),
        "CANCELLING" => ("취소 중".into(), "warn"),
        "COMPLETED" => ("완료".into(), "ok"),
        "FAILED" => ("실패".into(), "error"),
        "CANCELLED" => ("취소됨".into(), "neutral"),
        "INTERRUPTED" => ("중단됨".into(), "warn"),
        other => (other.to_owned(), "neutral"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_archive_server::support::platform::PlatformId;

    fn item(state: &str) -> VodQueueItem {
        VodQueueItem {
            platform: PlatformId::Soop,
            id: state.into(),
            vod_url: "url".into(),
            output_directory: "out".into(),
            state: state.into(),
            attempts: 1,
            message: String::new(),
            title: String::new(),
            streamer: String::new(),
            current_part: 1,
            part_count: 2,
            percent: 50.0,
            output_file: None,
            created_at: "now".into(),
            started_at: None,
            finished_at: None,
            updated_at: "now".into(),
            sort_order: 0,
            auto_retries: 0,
            next_retry_at: None,
        }
    }

    #[test]
    fn queue_actions_follow_runtime_contract() {
        let running = row(item("RUNNING"), None);
        assert!(running.can_cancel);
        assert!(!running.can_retry);
        assert!(!running.can_remove);
        let failed = row(item("FAILED"), None);
        assert!(!failed.can_cancel);
        assert!(failed.can_retry);
        assert!(failed.can_remove);
        let cancelling = row(item("CANCELLING"), None);
        assert!(!cancelling.can_cancel);
    }

    #[test]
    fn unknown_state_remains_visible() {
        let unknown = row(item("FUTURE_STATE"), None);
        assert_eq!(unknown.state_label, "FUTURE_STATE");
        assert_eq!(unknown.state_tone, "neutral");
    }

    #[test]
    fn summary_counts_active_queued_completed_and_failed() {
        let snapshot = VodQueueSnapshot {
            active_id: Some("RUNNING".into()),
            queued_count: 1,
            paused: true,
            items: vec![
                item("RUNNING"),
                item("QUEUED"),
                item("COMPLETED"),
                item("INTERRUPTED"),
            ],
        };
        let view = view(snapshot);
        assert_eq!(view.active, "1");
        assert_eq!(view.queued, "1");
        assert_eq!(view.completed, "1");
        assert_eq!(view.failed, "1");
        assert!(view.paused);
    }

    #[test]
    fn queued_rows_compute_positions_move_bounds_and_auto_retry_badges() {
        let mut q1 = item("QUEUED");
        q1.id = "q1".into();
        let mut q2 = item("QUEUED");
        q2.id = "q2".into();
        q2.auto_retries = 2;
        q2.next_retry_at = Some("2099-01-01T00:00:00Z".into());
        let mut q3 = item("QUEUED");
        q3.id = "q3".into();

        let view = view(VodQueueSnapshot {
            active_id: None,
            queued_count: 3,
            paused: false,
            items: vec![q1, q2, q3],
        });
        assert_eq!(view.rows[0].queue_position, Some(1));
        assert!(!view.rows[0].can_move_up);
        assert!(view.rows[0].can_move_down);
        assert!(!view.rows[0].can_retry);

        assert_eq!(view.rows[1].queue_position, Some(2));
        assert!(view.rows[1].can_move_up);
        assert!(view.rows[1].can_move_down);
        assert!(view.rows[1].waiting_auto_retry);
        assert!(view.rows[1].can_retry);
        assert_eq!(view.rows[1].state_label, "자동 재시도 대기");
        assert!(view.rows[1].auto_retry_label.contains("2/3"));

        assert_eq!(view.rows[2].queue_position, Some(3));
        assert!(view.rows[2].can_move_up);
        assert!(!view.rows[2].can_move_down);
    }
}
