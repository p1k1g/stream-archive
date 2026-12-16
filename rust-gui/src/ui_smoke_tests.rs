//! Presentation state & controller smoke tests for the GPUI desktop shell.
//! No database, provider credentials, or live desktop session is required.

use crate::{
    controller::{AppController, DesktopSignal, bind_core_snapshot},
    core_worker::Request,
    state::{MaintenanceSection, Page, QueueDisplayRow, SettingsView},
};
use stream_archive_server::{
    diagnostics::{
        DiagnosticCategory, DiagnosticItem, DiagnosticRequirement, DiagnosticStatus,
        DiagnosticsSnapshot, DiagnosticsSummary,
    },
    model::{VodQueueItem, VodQueueSnapshot},
    support::platform::PlatformId,
};

#[test]
fn native_navigation_and_watcher_toggle_preserve_input_guards() {
    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.runtime_ready = true;
    ctrl.state.live_loaded = true;
    ctrl.state.live_busy = false;
    ctrl.state.desktop_recovery_message =
        "Windows 트레이를 복구하지 못해 창을 다시 표시했습니다.".into();

    // Recovery banner must not block navigation, and remains dismissible.
    ctrl.select_page(Page::Channels);
    assert_eq!(ctrl.state.active_page, Page::Channels);
    assert!(!ctrl.state.desktop_recovery_message.is_empty());
    ctrl.dismiss_recovery_message();
    assert!(ctrl.state.desktop_recovery_message.is_empty());

    // LIVE watcher start/stop honor busy and runtime_ready guards.
    ctrl.select_page(Page::Live);
    let _ = rx.try_iter().count();
    ctrl.live_start();
    assert!(ctrl.state.live_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::LiveStart)));
    // Busy guard suppresses duplicate dispatches.
    ctrl.live_start();
    assert!(rx.try_recv().is_err());

    ctrl.state.live_busy = false;
    ctrl.state.live_running = true;
    ctrl.live_stop();
    assert!(ctrl.state.live_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::LiveStop)));

    // Diagnostics & Settings internal section boundaries.
    ctrl.state.maintenance_busy = false;
    ctrl.state.maintenance_loaded = true;
    ctrl.select_page(Page::Diagnostics);
    assert_eq!(ctrl.state.active_page, Page::Diagnostics);
    assert_eq!(
        ctrl.state.maintenance_section,
        MaintenanceSection::Diagnostics
    );
    ctrl.set_maintenance_section(MaintenanceSection::Logs);
    assert_eq!(ctrl.state.maintenance_section, MaintenanceSection::Logs);

    ctrl.select_page(Page::Settings);
    assert_eq!(ctrl.state.active_page, Page::Settings);
    assert_eq!(ctrl.state.settings_view, SettingsView::General);
    ctrl.set_settings_view(SettingsView::Manage);
    assert_eq!(ctrl.state.settings_view, SettingsView::Manage);
    assert_eq!(ctrl.state.maintenance_section, MaintenanceSection::Backup);

    // Every page is selectable cleanly.
    for page in Page::ALL {
        ctrl.select_page(page);
        assert_eq!(ctrl.state.active_page, page);
    }
}

#[test]
fn queue_expanded_row_survives_polling_replacement_by_id() {
    let (mut ctrl, _rx) = AppController::new_disconnected_for_test();
    ctrl.state.queue_busy = false;
    ctrl.state.queue_loaded = true;
    ctrl.state.queue_rows = vec![QueueDisplayRow {
        id: "polling-task".into(),
        title: "Queue task".into(),
        platform: "SOOP".into(),
        ..Default::default()
    }];

    ctrl.queue_toggle_expand("polling-task");
    assert_eq!(ctrl.state.expanded_queue_id, "polling-task");

    // Simulate a polling snapshot replacing the entire queue row vector with the same task ID.
    let snapshot = VodQueueSnapshot {
        items: vec![VodQueueItem {
            id: "polling-task".into(),
            title: "Queue task".into(),
            platform: PlatformId::Soop,
            state: "QUEUED".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (mut ctrl2, _rx2) = AppController::new_disconnected_for_test();
    ctrl2.state.expanded_queue_id = "polling-task".into();
    ctrl2.apply_queue_snapshot_for_test(snapshot);
    assert_eq!(ctrl2.state.expanded_queue_id, "polling-task");

    // Toggling again collapses it rather than re-opening.
    ctrl2.queue_toggle_expand("polling-task");
    assert!(ctrl2.state.expanded_queue_id.is_empty());

    // When the expanded task disappears from the snapshot, expanded_queue_id clears.
    ctrl2.queue_toggle_expand("polling-task");
    ctrl2.apply_queue_snapshot_for_test(VodQueueSnapshot::default());
    assert!(ctrl2.state.expanded_queue_id.is_empty());
}

#[test]
fn close_action_and_dialog_enforce_guards_and_signals() {
    let (mut ctrl, rx) = AppController::new_disconnected_for_test();

    // Blocked while initial settings load is still in progress.
    ctrl.state.settings_loaded = false;
    ctrl.state.settings_busy = true;
    assert!(!ctrl.handle_window_close_requested());
    assert!(ctrl.take_desktop_signals().is_empty());
    assert!(!ctrl.state.close_dialog_visible);

    // Loaded with TRAY action emits HideToTray signal cleanly.
    ctrl.state.settings_loaded = true;
    ctrl.state.settings_busy = false;
    ctrl.state.close_action = "TRAY".into();
    assert!(!ctrl.handle_window_close_requested());
    assert_eq!(ctrl.take_desktop_signals(), vec![DesktopSignal::HideToTray]);

    // ASK opens in-window dialog; cancel dismisses; remember dispatches RememberClose.
    ctrl.state.close_action = "ASK".into();
    assert!(!ctrl.handle_window_close_requested());
    assert!(ctrl.state.close_dialog_visible);
    ctrl.cancel_close_dialog();
    assert!(!ctrl.state.close_dialog_visible);

    assert!(!ctrl.handle_window_close_requested());
    ctrl.submit_close_choice("TRAY", true);
    assert!(ctrl.state.close_choice_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::RememberClose(ref a)) if a == "TRAY"));

    // EXIT dispatches PrepareExit without quitting prematurely.
    ctrl.state.close_choice_busy = false;
    ctrl.state.close_dialog_visible = false;
    ctrl.state.close_action = "EXIT".into();
    assert!(!ctrl.handle_window_close_requested());
    assert!(ctrl.state.desktop_exit_pending);
    assert!(matches!(rx.try_recv(), Ok(Request::PrepareExit)));
}

#[test]
fn password_prompt_and_core_snapshot_binding_work_cleanly() {
    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.live_busy = false;

    ctrl.open_password_prompt("SOOP:secret".into(), "비방 채널".into());
    assert_eq!(
        ctrl.state.password_prompt_target.as_deref(),
        Some("SOOP:secret")
    );
    ctrl.submit_live_password("1234".into());
    assert!(ctrl.state.password_prompt_target.is_none());
    assert!(ctrl.state.live_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::LivePassword { ref target, ref password }) if target == "SOOP:secret" && password == "1234"
    ));

    let diagnostics = DiagnosticsSnapshot {
        status: DiagnosticStatus::Ok,
        runtime_ready: true,
        attention_required: false,
        summary: DiagnosticsSummary {
            ok: 1,
            ..Default::default()
        },
        items: vec![DiagnosticItem {
            id: "database.integrity".into(),
            category: DiagnosticCategory::Database,
            requirement: DiagnosticRequirement::Required,
            name: "SQLite".into(),
            status: DiagnosticStatus::Ok,
            summary: "정상".into(),
            detail: "WAL mode".into(),
            remediation: String::new(),
        }],
    };
    bind_core_snapshot(&mut ctrl.state, diagnostics);
    assert_eq!(ctrl.state.diagnostics_rows.len(), 1);
    assert_eq!(ctrl.state.diagnostics_rows[0].name, "SQLite");
}

#[test]
fn backup_directory_pick_preserves_policy_revision_and_history_queues_busy_filter_changes() {
    use crate::core_worker::Response;
    use stream_archive_server::model::HistoryResponse;

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    let initial_policy_rev = ctrl.state.backup_revision;
    let initial_dir_rev = ctrl.state.backup_dir_revision;

    // Picking a backup folder updates only backup_dir_revision so edited policy inputs stay intact.
    ctrl.apply_response_for_test(Response::MaintenancePicked(Some(
        "D:/custom-backups".into(),
    )));
    assert_eq!(ctrl.state.backup_directory, "D:/custom-backups");
    assert_eq!(ctrl.state.backup_revision, initial_policy_rev);
    assert_ne!(ctrl.state.backup_dir_revision, initial_dir_rev);

    // Changing history filters while an older query is in flight queues a follow-up query with the latest filters.
    ctrl.state.history_busy = false;
    ctrl.history_set_view("LIVE");
    assert!(ctrl.state.history_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::HistoryLoad { ref view, .. }) if view == "LIVE"
    ));

    // User changes status + view while busy.
    ctrl.history_set_status("FAILED");
    ctrl.history_set_view("VOD");
    assert!(rx.try_recv().is_err());

    // When the stale LIVE response arrives, controller immediately dispatches the queued VOD/FAILED query.
    ctrl.apply_response_for_test(Response::History {
        history: HistoryResponse::default(),
        view: "LIVE".into(),
        message: None,
    });
    assert!(ctrl.state.history_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::HistoryLoad { ref view, ref filter })
            if view == "VOD" && filter.status.as_deref() == Some("FAILED")
    ));
}

#[test]
fn disconnected_worker_exit_emits_exit_now_and_busy_config_blocks_channel_edits() {
    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    // Drop receiver to simulate a terminated/disconnected core worker after startup failure.
    drop(rx);
    ctrl.begin_exit_check();
    assert_eq!(ctrl.take_desktop_signals(), vec![DesktopSignal::ExitNow]);

    // Channel mutations must be ignored while a save/reload is in flight.
    let (mut ctrl2, _rx2) = AppController::new_disconnected_for_test();
    ctrl2.state.config_busy = false;
    ctrl2.channels_add();
    assert_eq!(ctrl2.state.channels_rows.len(), 1);
    ctrl2.state.config_busy = true;
    ctrl2.channels_add();
    ctrl2.channels_edit(0, "account", "mutated".into());
    ctrl2.channels_select_platform(0, "CHZZK");
    ctrl2.channels_set_enabled(0, false);
    ctrl2.channels_remove(0);
    assert_eq!(ctrl2.state.channels_rows.len(), 1);
    assert!(ctrl2.state.channels_rows[0].account.is_empty());
    assert_eq!(ctrl2.state.channels_rows[0].platform, "SOOP");
    assert!(ctrl2.state.channels_rows[0].enabled);

    // General setting mutations must also be ignored while settings_busy is true.
    use crate::core_worker::Response;
    use stream_archive_server::environment_settings::{EnvironmentSetting, SettingKind};
    ctrl2.apply_response_for_test(Response::Snapshot {
        fields: Some(vec![EnvironmentSetting {
            key: "OUTPUT_DIR".into(),
            value: "C:/archive".into(),
            description: "output".into(),
            kind: SettingKind::Directory,
        }]),
        diagnostics: DiagnosticsSnapshot {
            status: DiagnosticStatus::Ok,
            runtime_ready: true,
            attention_required: false,
            summary: DiagnosticsSummary::default(),
            items: Vec::new(),
        },
        window_bounds: Some("100,80,1280,800,0".into()),
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert!(!ctrl2.state.settings_busy);
    assert_eq!(
        ctrl2.state.window_bounds_spec.as_deref(),
        Some("100,80,1280,800,0")
    );
    ctrl2.state.settings_busy = true;
    ctrl2.settings_edit(0, "D:/ignored".into());
    ctrl2.settings_set_key("OUTPUT_DIR", "E:/ignored".into());
    assert_eq!(ctrl2.state.settings_rows[0].value, "C:/archive");
    assert!(!ctrl2.state.settings_dirty);
}

#[test]
fn live_search_status_sort_and_open_stream_work_cleanly() {
    use crate::core_worker::Response;
    use stream_archive_server::model::{ChannelRuntimeStatus, NativeWatcherStatus};

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.set_window_visible(true);
    let generation = ctrl.live_model.generation();
    let _ = rx.try_iter().count();

    let status = NativeWatcherStatus {
        running: true,
        engine: "test",
        channel_count: 4,
        recording_count: 1,
        offline_count: 1,
        error_count: 1,
        channels: vec![
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "alpha".into(),
                name: "알파".into(),
                status: "OFFLINE".into(),
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Chzzk,
                account: "beta".into(),
                name: "베타".into(),
                status: "ERROR".into(),
                detail: Some("HTTP 500".into()),
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "gamma".into(),
                name: "감마".into(),
                status: "PASSWORD_REQUIRED".into(),
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Kick,
                account: "delta".into(),
                name: "델타".into(),
                status: "RECORDING".into(),
                title: Some("라이브 방송 중".into()),
                bno: Some("999".into()),
                started_at: Some("2026-11-22T01:00:00Z".into()),
                size_bytes: 2 * 1024 * 1024,
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    ctrl.apply_response_for_test(Response::Live {
        generation: Some(generation),
        status,
        refresh_thumbnails: false,
        message: None,
        poll: false,
    });

    // Default sort mode is STATUS: RECORDING > PASSWORD_REQUIRED > ERROR > OFFLINE.
    let order: Vec<&str> = ctrl
        .live_model
        .rows
        .iter()
        .map(|r| r.status.as_str())
        .collect();
    assert_eq!(
        order,
        vec!["RECORDING", "PASSWORD_REQUIRED", "ERROR", "OFFLINE"]
    );
    assert!(!ctrl.live_model.rows[0].elapsed.is_empty());

    // Switching to ORDER restores upstream order.
    ctrl.set_live_sort_mode("ORDER");
    let order2: Vec<&str> = ctrl
        .live_model
        .rows
        .iter()
        .map(|r| r.account.as_str())
        .collect();
    assert_eq!(order2, vec!["alpha", "beta", "gamma", "delta"]);

    // Search filters by name, account, title, or platform.
    ctrl.set_live_search("라이브".into());
    assert_eq!(ctrl.live_model.rows.len(), 1);
    assert_eq!(ctrl.live_model.rows[0].account, "delta");

    // Open stream dispatches Request::OpenLiveStream.
    ctrl.live_open_stream("KICK".into(), "delta".into());
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::OpenLiveStream { ref platform, ref account })
            if platform == "KICK" && account == "delta"
    ));
}

#[test]
fn gpui_exit_modal_window_bounds_and_tray_alerts_deduplicate() {
    use crate::core_worker::Response;
    use stream_archive_server::{
        model::{ChannelRuntimeStatus, NativeWatcherStatus},
        storage_service::{StorageSnapshot, StorageVolume},
    };

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.notify_record_start = true;
    ctrl.state.notify_warning = true;

    // Before the initial Snapshot arrives, periodic bounds capture must NOT overwrite saved bounds.
    ctrl.mark_initial_window_opened();
    ctrl.save_window_bounds("0,0,1180,740,0".into());
    assert!(rx.try_recv().is_err());

    // When a late initial Snapshot arrives with saved bounds, emit ApplyWindowBounds and unlock saving.
    ctrl.apply_response_for_test(Response::Snapshot {
        fields: None,
        diagnostics: DiagnosticsSnapshot {
            status: DiagnosticStatus::Ok,
            runtime_ready: true,
            attention_required: false,
            summary: DiagnosticsSummary::default(),
            items: Vec::new(),
        },
        window_bounds: Some("200,150,1400,900,1".into()),
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert_eq!(
        ctrl.take_desktop_signals(),
        vec![DesktopSignal::ApplyWindowBounds(
            "200,150,1400,900,1".into()
        )]
    );

    // Saving identical window bounds only dispatches once after initialization.
    ctrl.save_window_bounds("120,90,1280,820,0".into());
    ctrl.save_window_bounds("120,90,1280,820,0".into());
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::SaveWindowBounds(ref s)) if s == "120,90,1280,820,0"
    ));
    assert!(rx.try_recv().is_err());

    // ExitCheck(Ok(true)) opens GPUI exit modal and requests window visibility.
    ctrl.state.desktop_exit_pending = true;
    ctrl.apply_response_for_test(Response::ExitCheck(Ok(true)));
    assert!(ctrl.state.exit_confirm_visible);
    assert!(
        ctrl.take_desktop_signals()
            .contains(&DesktopSignal::EnsureWindowVisible)
    );

    // Cancelling closes the modal and clears desktop_exit_pending.
    ctrl.complete_exit_confirmation(false);
    assert!(!ctrl.state.exit_confirm_visible);
    assert!(!ctrl.state.desktop_exit_pending);

    // ExitCheck(Ok(false)) shuts down immediately without modal.
    ctrl.state.desktop_exit_pending = true;
    ctrl.apply_response_for_test(Response::ExitCheck(Ok(false)));
    assert!(!ctrl.state.exit_confirm_visible);
    assert!(matches!(rx.try_recv(), Ok(Request::Shutdown)));

    // Initial LIVE snapshot seeds alert baseline without firing stale alerts,
    // but emits WatcherStateChanged(true).
    let base_live = NativeWatcherStatus {
        running: true,
        channels: vec![ChannelRuntimeStatus {
            platform: PlatformId::Chzzk,
            account: "ch1".into(),
            name: "채널1".into(),
            status: "OFFLINE".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: base_live,
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    let signals = ctrl.take_desktop_signals();
    assert_eq!(signals, vec![DesktopSignal::WatcherStateChanged(true)]);

    // Transition to RECORDING and ERROR fires exactly one alert each; repeat does not spam.
    let active_live = NativeWatcherStatus {
        running: true,
        channels: vec![
            ChannelRuntimeStatus {
                platform: PlatformId::Chzzk,
                account: "ch1".into(),
                name: "채널1".into(),
                status: "RECORDING".into(),
                bno: Some("555".into()),
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "ch2".into(),
                name: "채널2".into(),
                status: "ERROR".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: active_live.clone(),
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    let signals = ctrl.take_desktop_signals();
    assert_eq!(
        signals
            .iter()
            .filter(|s| matches!(s, DesktopSignal::TrayAlert { .. }))
            .count(),
        2
    );

    // Polling the exact same state emits zero duplicate alerts.
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: active_live,
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    assert!(ctrl.take_desktop_signals().is_empty());

    // CRITICAL storage volume alerts once and does not repeat while still critical.
    let crit_storage = StorageSnapshot {
        threshold_gb: 20.0,
        database_size_bytes: 0,
        volumes: vec![StorageVolume {
            probe_path: "G:\\".into(),
            paths: vec!["G:\\chzzk".into()],
            roles: vec!["채널 저장".into()],
            total_bytes: 1_000_000_000,
            free_bytes: 1_000_000,
            used_percent: 99.9,
            threshold_gb: 20.0,
            status: "CRITICAL".into(),
            error: None,
        }],
    };
    ctrl.apply_response_for_test(Response::Storage {
        generation: 0,
        snapshot: crit_storage.clone(),
        message: None,
        poll: false,
    });
    assert!(
        ctrl.take_desktop_signals()
            .iter()
            .any(|s| matches!(s, DesktopSignal::TrayAlert { warning: true, .. }))
    );
    ctrl.apply_response_for_test(Response::Storage {
        generation: 0,
        snapshot: crit_storage,
        message: None,
        poll: false,
    });
    assert!(ctrl.take_desktop_signals().is_empty());

    // Channels search & platform filter state, plus adding while filtered.
    ctrl.state.config_busy = false;
    ctrl.set_channels_platform_filter("CHZZK");
    ctrl.set_channels_search("테스트".into());
    assert_eq!(ctrl.state.channels_platform_filter, "CHZZK");
    assert_eq!(ctrl.state.channels_search, "테스트");
    ctrl.channels_add();
    assert!(ctrl.state.channels_search.is_empty());
    assert_eq!(ctrl.state.channels_rows.last().unwrap().platform, "CHZZK");
    ctrl.set_channels_platform_filter("INVALID");
    assert_eq!(ctrl.state.channels_platform_filter, "ALL");
}

#[test]
fn v1_1_0_automation_playback_startup_and_update_check_flows() {
    use crate::core_worker::Response;
    use stream_archive_server::{
        environment_settings::{EnvironmentSetting, SettingKind},
        model::NativeWatcherStatus,
        update_check::ReleaseUpdateInfo,
    };

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();

    // Snapshot with auto_start_watcher=Y & start_minimized_tray=Y (non-first-run).
    ctrl.apply_response_for_test(Response::Snapshot {
        fields: Some(vec![
            EnvironmentSetting {
                key: "GUI_AUTO_START_WATCHER".into(),
                value: "Y".into(),
                description: String::new(),
                kind: SettingKind::Text,
            },
            EnvironmentSetting {
                key: "GUI_START_MINIMIZED_TRAY".into(),
                value: "Y".into(),
                description: String::new(),
                kind: SettingKind::Text,
            },
            EnvironmentSetting {
                key: "FILE_NAME_PATTERN".into(),
                value: "BJ_TITLE".into(),
                description: String::new(),
                kind: SettingKind::Text,
            },
        ]),
        diagnostics: DiagnosticsSnapshot::from_items(Vec::new()),
        window_bounds: None,
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert!(ctrl.state.auto_start_watcher);
    assert!(ctrl.should_start_minimized_to_tray());
    // Not triggered before initial Live state arrives.
    assert!(rx.try_recv().is_err());

    // Initial Live snapshot arrives (stopped) -> auto-starts watcher exactly once.
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: NativeWatcherStatus {
            running: false,
            ..Default::default()
        },
        refresh_thumbnails: false,
        message: None,
        poll: false,
    });
    assert!(matches!(rx.try_recv(), Ok(Request::LiveStart)));
    assert!(ctrl.state.live_busy);

    // Subsequent stopped Live response does not re-trigger auto-start.
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: NativeWatcherStatus {
            running: false,
            ..Default::default()
        },
        refresh_thumbnails: false,
        message: None,
        poll: false,
    });
    assert!(rx.try_recv().is_err());

    // Media file open dispatches Request::OpenMediaFile and reports errors on active History tab.
    ctrl.state.active_page = Page::History;
    ctrl.open_media_file(r"D:\recordings\test.ts".into());
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::OpenMediaFile(p)) if p == r"D:\recordings\test.ts"
    ));
    ctrl.apply_response_for_test(Response::MediaFileOpened(Err("missing".into())));
    assert!(ctrl.state.history_message.contains("영상 재생 실패"));

    // Windows startup toggle round-trip.
    ctrl.set_windows_startup(true);
    assert!(ctrl.state.windows_startup_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::SetWindowsStartup(true))
    ));
    ctrl.apply_response_for_test(Response::WindowsStartup(Ok(true)));
    assert!(!ctrl.state.windows_startup_busy);
    assert!(ctrl.state.windows_startup_enabled);

    // Manual update check + banner dismiss + release URL open.
    ctrl.check_updates_manual();
    assert!(ctrl.state.update_checking);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::CheckUpdates { manual: true })
    ));
    ctrl.apply_response_for_test(Response::UpdateCheck {
        manual: true,
        result: Ok(ReleaseUpdateInfo {
            current_version: "1.1.0".into(),
            latest_version: "1.2.0".into(),
            update_available: true,
            release_url: "https://github.com/p1k1g/stream-archive/releases/tag/v1.2.0".into(),
        }),
    });
    assert!(!ctrl.state.update_checking);
    assert!(ctrl.state.update_available);
    assert!(!ctrl.state.update_dismissed);
    ctrl.open_release_url();
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::OpenReleaseUrl(url)) if url.ends_with("/tag/v1.2.0")
    ));
    ctrl.dismiss_update_banner();
    assert!(ctrl.state.update_dismissed);
}

#[test]
fn enabling_auto_start_watcher_mid_session_applies_only_on_next_launch() {
    use crate::core_worker::Response;
    use stream_archive_server::{
        environment_settings::{EnvironmentSetting, SettingKind},
        model::NativeWatcherStatus,
    };

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    assert!(!ctrl.has_initial_startup_decision());

    // Initial startup snapshot has GUI_AUTO_START_WATCHER=N.
    ctrl.apply_response_for_test(Response::Snapshot {
        fields: Some(vec![EnvironmentSetting {
            key: "GUI_AUTO_START_WATCHER".into(),
            value: "N".into(),
            description: String::new(),
            kind: SettingKind::Text,
        }]),
        diagnostics: DiagnosticsSnapshot::from_items(Vec::new()),
        window_bounds: None,
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert!(ctrl.has_initial_startup_decision());
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: NativeWatcherStatus {
            running: false,
            ..Default::default()
        },
        refresh_thumbnails: false,
        message: None,
        poll: false,
    });
    assert!(rx.try_recv().is_err());

    // User later enables GUI_AUTO_START_WATCHER=Y and saves -> must NOT auto-start immediately.
    ctrl.apply_response_for_test(Response::Snapshot {
        fields: Some(vec![EnvironmentSetting {
            key: "GUI_AUTO_START_WATCHER".into(),
            value: "Y".into(),
            description: String::new(),
            kind: SettingKind::Text,
        }]),
        diagnostics: DiagnosticsSnapshot::from_items(Vec::new()),
        window_bounds: None,
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert!(ctrl.state.auto_start_watcher);
    assert!(rx.try_recv().is_err());
}

#[test]
fn v1_1_1_finish_notification_queue_bulk_logs_and_shortcuts_flows() {
    use crate::core_worker::Response;
    use stream_archive_server::{
        environment_settings::{EnvironmentSetting, SettingKind},
        model::{ChannelRuntimeStatus, NativeWatcherStatus},
    };

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.notify_record_start = false;
    ctrl.state.notify_warning = true;

    // GUI_NOTIFY_RECORD_FINISH binds cleanly from Snapshot.
    ctrl.apply_response_for_test(Response::Snapshot {
        fields: Some(vec![EnvironmentSetting {
            key: "GUI_NOTIFY_RECORD_FINISH".into(),
            value: "Y".into(),
            description: String::new(),
            kind: SettingKind::Text,
        }]),
        diagnostics: DiagnosticsSnapshot::from_items(Vec::new()),
        window_bounds: None,
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert!(ctrl.state.notify_record_finish);

    // Baseline LIVE snapshot with one active recording.
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: NativeWatcherStatus {
            running: true,
            channels: vec![ChannelRuntimeStatus {
                platform: PlatformId::Chzzk,
                account: "ch1".into(),
                name: "치지지".into(),
                status: "RECORDING".into(),
                bno: Some("101".into()),
                started_at: Some("2026-11-26T00:00:00Z".into()),
                size_bytes: 5 * 1024 * 1024,
                ..Default::default()
            }],
            ..Default::default()
        },
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    let _ = ctrl.take_desktop_signals();

    // Recording finishes cleanly (OFFLINE) -> emits finish TrayAlert with file size once.
    let offline_status = NativeWatcherStatus {
        running: true,
        channels: vec![ChannelRuntimeStatus {
            platform: PlatformId::Chzzk,
            account: "ch1".into(),
            name: "치지지".into(),
            status: "OFFLINE".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: offline_status.clone(),
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    let signals = ctrl.take_desktop_signals();
    assert!(signals.iter().any(|s| matches!(
        s,
        DesktopSignal::TrayAlert { title, body, warning: false }
            if title == "Stream Archive LIVE 녹화 완료"
                && body.contains("[CHZZK] 치지지")
                && body.contains("5.0 MiB")
    )));

    // Repeated OFFLINE poll emits zero duplicate finish alerts.
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: offline_status,
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    assert!(ctrl.take_desktop_signals().is_empty());

    // Transitioning RECORDING -> ERROR suppresses finish alert and emits warning alert instead.
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: NativeWatcherStatus {
            running: true,
            channels: vec![ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "ch2".into(),
                name: "숲채널".into(),
                status: "RECORDING".into(),
                bno: Some("202".into()),
                size_bytes: 1024 * 1024,
                ..Default::default()
            }],
            ..Default::default()
        },
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    let _ = ctrl.take_desktop_signals();
    ctrl.apply_response_for_test(Response::Live {
        generation: None,
        status: NativeWatcherStatus {
            running: true,
            channels: vec![ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "ch2".into(),
                name: "숲채널".into(),
                status: "ERROR".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        refresh_thumbnails: false,
        message: None,
        poll: true,
    });
    let signals = ctrl.take_desktop_signals();
    assert!(!signals.iter().any(|s| matches!(
        s,
        DesktopSignal::TrayAlert { title, .. } if title == "Stream Archive LIVE 녹화 완료"
    )));
    assert!(
        signals
            .iter()
            .any(|s| matches!(s, DesktopSignal::TrayAlert { warning: true, .. }))
    );

    // Disabling GUI_NOTIFY_RECORD_FINISH suppresses finish alert.
    ctrl.apply_response_for_test(Response::Snapshot {
        fields: Some(vec![EnvironmentSetting {
            key: "GUI_NOTIFY_RECORD_FINISH".into(),
            value: "N".into(),
            description: String::new(),
            kind: SettingKind::Text,
        }]),
        diagnostics: DiagnosticsSnapshot::from_items(Vec::new()),
        window_bounds: None,
        first_run: false,
        startup_failed: false,
        message: String::new(),
    });
    assert!(!ctrl.state.notify_record_finish);

    // Queue bulk actions & media playback error routing on Queue page.
    let _ = rx.try_iter().count();
    ctrl.state.queue_busy = false;
    ctrl.queue_clear_completed();
    assert!(ctrl.state.queue_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::QueueClearCompleted)));

    ctrl.state.queue_busy = false;
    ctrl.queue_retry_failed();
    assert!(ctrl.state.queue_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::QueueRetryFailed)));

    ctrl.state.active_page = Page::Queue;
    ctrl.apply_response_for_test(Response::MediaFileOpened(Err("file missing".into())));
    assert!(ctrl.state.queue_message.contains("영상 재생 실패"));

    // Log filters, search, and collapsible advanced settings toggle.
    ctrl.set_log_level_filter("WARN_ERR");
    assert_eq!(ctrl.state.log_level_filter, "WARN_ERR");
    ctrl.set_log_level_filter("UNKNOWN");
    assert_eq!(ctrl.state.log_level_filter, "ALL");
    ctrl.set_log_search("CHZZK".into());
    assert_eq!(ctrl.state.log_search, "CHZZK");
    assert!(!ctrl.state.settings_advanced_open);
    ctrl.toggle_settings_advanced();
    assert!(ctrl.state.settings_advanced_open);

    // refresh_active_page dispatches appropriate requests per active tab.
    ctrl.state.queue_busy = false;
    ctrl.state.active_page = Page::Queue;
    let _ = rx.try_iter().count();
    ctrl.refresh_active_page();
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::QueueStatus { poll: false })
    ));

    ctrl.state.history_busy = false;
    ctrl.state.active_page = Page::History;
    let _ = rx.try_iter().count();
    ctrl.refresh_active_page();
    assert!(matches!(rx.try_recv(), Ok(Request::HistoryLoad { .. })));

    ctrl.state.live_busy = false;
    ctrl.state.storage_busy = false;
    ctrl.state.active_page = Page::Live;
    let _ = rx.try_iter().count();
    ctrl.refresh_active_page();
    assert!(matches!(rx.try_recv(), Ok(Request::LiveRefresh)));
}

#[test]
fn v1_2_batch_vod_enqueue_and_webhook_actions_dispatch_cleanly() {
    use crate::controller::ProviderSaveInput;
    use crate::core_worker::Response;

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.queue_busy = false;
    ctrl.state.config_busy = false;

    // Batch VOD enqueue validation & dispatch
    ctrl.vod_toggle_batch();
    assert!(ctrl.state.vod_batch_open);
    ctrl.vod_enqueue_batch();
    assert!(ctrl.state.vod_batch_message.contains("한 줄에 하나씩"));

    ctrl.vod_edit_batch_urls(
        "# comment\nhttps://vod.sooplive.com/player/111\nhttps://chzzk.naver.com/video/222\n"
            .into(),
    );
    ctrl.vod_edit_output(r"C:\SOOP_VOD".into());
    ctrl.vod_select_batch_quality("best[height<=1080]".into());
    let _ = rx.try_iter().count();
    ctrl.vod_enqueue_batch();
    assert!(ctrl.state.queue_busy);
    match rx.try_recv() {
        Ok(Request::QueueEnqueueBatch {
            urls,
            quality,
            output_directory,
            merge,
        }) => {
            assert_eq!(urls.len(), 2);
            assert_eq!(quality, "best[height<=1080]");
            assert_eq!(output_directory, r"C:\SOOP_VOD");
            assert!(merge);
        }
        _ => panic!("expected QueueEnqueueBatch"),
    }

    // Applying QueueBatch response clears textarea when no failures occurred
    let before_rev = ctrl.state.vod_batch_revision;
    ctrl.apply_response_for_test(Response::QueueBatch {
        snapshot: VodQueueSnapshot::default(),
        message: "2건 대기열에 등록했습니다".into(),
        clear_input: true,
    });
    assert!(!ctrl.state.queue_busy);
    assert!(ctrl.state.vod_batch_urls.is_empty());
    assert_eq!(ctrl.state.vod_batch_revision, before_rev.wrapping_add(1));

    // Webhook test, save, and clear actions
    let _ = rx.try_iter().count();
    ctrl.provider_test_webhook();
    assert!(matches!(rx.try_recv(), Ok(Request::WebhookTest)));

    let sample_discord = format!(
        "https://{}/api/webhooks/{}/{}",
        "discord.com", "1234567890", "sample_token_value"
    );
    ctrl.provider_save(ProviderSaveInput {
        username: String::new(),
        worker_url: String::new(),
        telegram_chat_id: "-100123456".into(),
        soop_password: String::new(),
        worker_api_key: String::new(),
        chzzk_nid_aut: String::new(),
        chzzk_nid_ses: String::new(),
        kick_token: String::new(),
        discord_webhook: sample_discord.clone(),
        telegram_bot_token: format!("{}:{}", "123456", "SampleBotSecretToken"),
    });
    assert!(ctrl.state.config_busy);
    match rx.try_recv() {
        Ok(Request::ProviderSave {
            telegram_chat_id,
            secrets,
            ..
        }) => {
            assert_eq!(telegram_chat_id, "-100123456");
            assert_eq!(secrets.get("DISCORD_WEBHOOK_URL"), Some(&sample_discord));
            assert!(secrets.contains_key("TELEGRAM_BOT_TOKEN"));
        }
        _ => panic!("expected ProviderSave"),
    }

    ctrl.state.config_busy = false;
    ctrl.provider_clear("WEBHOOK");
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::ClearProviderCredentials(ref p)) if p == "WEBHOOK"
    ));
}

#[test]
fn remux_status_and_history_delete_clear_flows_work_cleanly() {
    use crate::controller::DesktopSignal;
    use crate::core_worker::Response;
    use stream_archive_server::{
        history_service::HistoryEntryKind,
        model::{HistoryResponse, LiveHistoryItem, VodHistoryItem},
        support::platform::PlatformId,
    };

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    let _ = rx.try_iter().count();

    // DesktopStatus updates remux_active_count and tray summary signal.
    ctrl.apply_response_for_test(Response::DesktopStatus {
        summary: "녹화 0개 / Remux 2개 / 다운로드 0개 / 대기 0개 / 감시 중지".into(),
        remux_active: 2,
    });
    assert_eq!(ctrl.state.remux_active_count, 2);
    assert!(ctrl.take_desktop_signals().iter().any(|sig| matches!(
        sig,
        DesktopSignal::StatusUpdated(summary) if summary.contains("Remux 2개")
    )));

    // Active rows have can_delete=false; finished rows have can_delete=true.
    ctrl.apply_response_for_test(Response::History {
        history: HistoryResponse {
            live: vec![
                LiveHistoryItem {
                    id: "live-rec".into(),
                    platform: PlatformId::Soop,
                    account: "a".into(),
                    channel_name: "A".into(),
                    bno: None,
                    title: Some("녹화 중".into()),
                    file_path: Some(r"C:\rec\live.ts".into()),
                    started_at: "2026-12-15T01:00:00Z".into(),
                    ended_at: None,
                    duration_seconds: 0,
                    size_bytes: 0,
                    reason: None,
                    status: "RECORDING".into(),
                },
                LiveHistoryItem {
                    id: "live-done".into(),
                    platform: PlatformId::Chzzk,
                    account: "b".into(),
                    channel_name: "B".into(),
                    bno: None,
                    title: Some("완료됨".into()),
                    file_path: Some(r"C:\rec\done.mp4".into()),
                    started_at: "2026-12-15T00:00:00Z".into(),
                    ended_at: Some("2026-12-15T00:30:00Z".into()),
                    duration_seconds: 1800,
                    size_bytes: 1024,
                    reason: None,
                    status: "COMPLETED".into(),
                },
            ],
            vod: vec![VodHistoryItem {
                id: "vod-fail".into(),
                platform: PlatformId::Kick,
                kind: "DOWNLOAD".into(),
                vod_url: "https://kick.com/video/1".into(),
                title: "실패 VOD".into(),
                streamer: "s".into(),
                part_count: 1,
                state: "FAILED".into(),
                output_file: None,
                message: "err".into(),
                started_at: Some("2026-12-15T00:10:00Z".into()),
                finished_at: Some("2026-12-15T00:11:00Z".into()),
            }],
        },
        view: "ALL".into(),
        message: None,
    });
    assert!(!ctrl.state.history_busy);
    let rec_row = ctrl
        .state
        .history_rows
        .iter()
        .find(|r| r.id == "live-rec")
        .unwrap();
    assert!(!rec_row.can_delete);
    let done_row = ctrl
        .state
        .history_rows
        .iter()
        .find(|r| r.id == "live-done")
        .unwrap();
    assert!(done_row.can_delete);

    // Delete modal defaults delete_file=false, allows opt-in, and dispatches HistoryDelete.
    ctrl.prompt_delete_history(
        "LIVE".into(),
        "live-done".into(),
        "완료됨".into(),
        r"C:\rec\done.mp4".into(),
    );
    assert!(
        ctrl.state
            .history_delete_confirm
            .as_ref()
            .is_some_and(|p| !p.delete_file)
    );
    ctrl.set_delete_history_file(true);
    assert!(
        ctrl.state
            .history_delete_confirm
            .as_ref()
            .is_some_and(|p| p.delete_file)
    );
    ctrl.confirm_delete_history();
    assert!(ctrl.state.history_delete_confirm.is_none());
    assert!(ctrl.state.history_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::HistoryDelete {
            kind: HistoryEntryKind::Live,
            ref id,
            delete_file: true,
            ..
        }) if id == "live-done"
    ));

    // Clear failed dispatches scoped HistoryClearFailed matching active history_view.
    ctrl.state.history_busy = false;
    ctrl.state.history_view = "VOD".into();
    ctrl.clear_failed_history();
    assert!(ctrl.state.history_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::HistoryClearFailed {
            scope: Some(HistoryEntryKind::Vod),
            ..
        })
    ));
}

#[test]
fn channel_overrides_io_guards_and_muted_live_alerts_work_cleanly() {
    use crate::core_worker::Response;
    use std::collections::BTreeMap;
    use stream_archive_server::model::{Channel, ChannelRuntimeStatus, NativeWatcherStatus};

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.config_busy = false;
    let _ = rx.try_iter().count();

    // Exporting with no channels is blocked cleanly.
    ctrl.channels_export();
    assert!(!ctrl.state.config_busy);
    assert!(ctrl.state.config_message.contains("내보낼 채널이 없습니다"));
    assert!(rx.try_recv().is_err());

    // Importing while clean dispatches Request::ChannelsImport.
    ctrl.channels_import();
    assert!(ctrl.state.config_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::ChannelsImport)));

    // Load two saved channels via Configuration response.
    ctrl.apply_response_for_test(Response::Configuration {
        channels: vec![
            Channel {
                platform: PlatformId::Soop,
                name: "Alpha".into(),
                account: "alpha".into(),
                ..Default::default()
            },
            Channel {
                platform: PlatformId::Kick,
                name: "Beta".into(),
                account: "beta".into(),
                quality_override: "720p60".into(),
                remux_override: "MP4".into(),
                mute_notifications: true,
                notes: "해외".into(),
                ..Default::default()
            },
        ],
        username: String::new(),
        worker_url: String::new(),
        telegram_chat_id: String::new(),
        secrets: BTreeMap::new(),
        reload_channels: true,
        reload_provider: false,
        message: String::new(),
    });
    assert!(!ctrl.state.config_busy);
    assert!(!ctrl.state.channels_dirty);
    assert_eq!(ctrl.state.channels_rows.len(), 2);
    assert_eq!(ctrl.state.channels_rows[0].override_count(), 0);
    assert_eq!(ctrl.state.channels_rows[1].override_count(), 4);

    // Clean export dispatches Request::ChannelsExport.
    ctrl.channels_export();
    assert!(ctrl.state.config_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::ChannelsExport)));
    ctrl.state.config_busy = false;

    // Expanding row 1, editing overrides marks dirty and blocks both import and export.
    ctrl.channels_toggle_expand(1);
    assert_eq!(ctrl.state.expanded_channel_index, Some(1));
    ctrl.channels_edit(0, "quality_override", "1080p60".into());
    ctrl.channels_edit(0, "remux_override", "mkv".into());
    ctrl.channels_edit(0, "notes", "메인".into());
    ctrl.channels_set_mute_notifications(0, true);
    assert!(ctrl.state.channels_dirty);
    assert_eq!(ctrl.state.channels_rows[0].remux_override, "MKV");
    assert_eq!(ctrl.state.channels_rows[0].override_count(), 4);

    ctrl.channels_export();
    assert!(!ctrl.state.config_busy);
    assert!(ctrl.state.config_message.contains("저장되지 않은"));
    assert!(rx.try_recv().is_err());

    ctrl.channels_import();
    assert!(!ctrl.state.config_busy);
    assert!(ctrl.state.config_message.contains("저장되지 않은"));
    assert!(rx.try_recv().is_err());

    // Removing row 0 shifts expanded index 1 -> 0; reloading clears expanded index.
    ctrl.channels_remove(0);
    assert_eq!(ctrl.state.expanded_channel_index, Some(0));
    ctrl.apply_response_for_test(Response::Configuration {
        channels: Vec::new(),
        username: String::new(),
        worker_url: String::new(),
        telegram_chat_id: String::new(),
        secrets: BTreeMap::new(),
        reload_channels: true,
        reload_provider: false,
        message: String::new(),
    });
    assert_eq!(ctrl.state.expanded_channel_index, None);

    // Muted channels must suppress desktop start, finish (even if muted mid-recording), and error alerts.
    ctrl.state.notify_record_start = true;
    ctrl.state.notify_record_finish = true;
    ctrl.state.notify_warning = true;
    let generation = ctrl.live_model.generation();
    let send_live = |ctrl: &mut AppController, channels: Vec<ChannelRuntimeStatus>| {
        ctrl.apply_response_for_test(Response::Live {
            generation: Some(generation),
            status: NativeWatcherStatus {
                running: true,
                engine: "test",
                channel_count: channels.len(),
                channels,
                ..Default::default()
            },
            refresh_thumbnails: false,
            message: None,
            poll: false,
        });
    };

    // Baseline tick (initial snapshot does not emit alerts).
    send_live(
        &mut ctrl,
        vec![
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "muted".into(),
                name: "무음채널".into(),
                status: "OFFLINE".into(),
                mute_notifications: true,
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "loud".into(),
                name: "알림채널".into(),
                status: "OFFLINE".into(),
                mute_notifications: false,
                ..Default::default()
            },
        ],
    );
    let _ = ctrl.take_desktop_signals();

    // Both start recording: only unmuted channel triggers start TrayAlert.
    send_live(
        &mut ctrl,
        vec![
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "muted".into(),
                name: "무음채널".into(),
                status: "RECORDING".into(),
                bno: Some("100".into()),
                mute_notifications: true,
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "loud".into(),
                name: "알림채널".into(),
                status: "RECORDING".into(),
                bno: Some("200".into()),
                mute_notifications: false,
                ..Default::default()
            },
        ],
    );
    let start_alerts: Vec<String> = ctrl
        .take_desktop_signals()
        .into_iter()
        .filter_map(|sig| match sig {
            DesktopSignal::TrayAlert { body, .. } => Some(body),
            _ => None,
        })
        .collect();
    assert_eq!(start_alerts.len(), 1);
    assert!(start_alerts[0].contains("알림채널"));
    assert!(!start_alerts[0].contains("무음채널"));

    // Muted finishes + enters error later; loud becomes muted at finish tick -> zero alerts.
    send_live(
        &mut ctrl,
        vec![
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "muted".into(),
                name: "무음채널".into(),
                status: "ERROR".into(),
                mute_notifications: true,
                ..Default::default()
            },
            ChannelRuntimeStatus {
                platform: PlatformId::Soop,
                account: "loud".into(),
                name: "알림채널".into(),
                status: "OFFLINE".into(),
                mute_notifications: true,
                ..Default::default()
            },
        ],
    );
    let muted_alerts: Vec<_> = ctrl
        .take_desktop_signals()
        .into_iter()
        .filter(|sig| matches!(sig, DesktopSignal::TrayAlert { .. }))
        .collect();
    assert!(muted_alerts.is_empty());
}

#[test]
fn queue_pause_reorder_and_auto_retry_controls_dispatch_and_render_cleanly() {
    use crate::core_worker::Response;
    use stream_archive_server::model::QueueMoveDirection;

    let (mut ctrl, rx) = AppController::new_disconnected_for_test();
    ctrl.state.queue_busy = false;
    let _ = rx.try_iter().count();

    // Pause toggle dispatches Request::QueueSetPaused(true), blocked while busy.
    ctrl.queue_toggle_pause();
    assert!(ctrl.state.queue_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::QueueSetPaused(true))));
    ctrl.queue_toggle_pause();
    assert!(rx.try_recv().is_err());

    // Applying paused snapshot with 2 queued items (one waiting on auto-retry backoff).
    ctrl.apply_response_for_test(Response::Queue {
        snapshot: VodQueueSnapshot {
            active_id: None,
            queued_count: 2,
            paused: true,
            items: vec![
                VodQueueItem {
                    id: "q-first".into(),
                    platform: PlatformId::Soop,
                    state: "QUEUED".into(),
                    title: "첫 번째".into(),
                    sort_order: 1,
                    ..Default::default()
                },
                VodQueueItem {
                    id: "q-second".into(),
                    platform: PlatformId::Chzzk,
                    state: "QUEUED".into(),
                    title: "두 번째".into(),
                    sort_order: 2,
                    auto_retries: 1,
                    next_retry_at: Some("2099-01-01T00:00:00Z".into()),
                    ..Default::default()
                },
            ],
        },
        message: None,
        poll: false,
    });
    assert!(!ctrl.state.queue_busy);
    assert!(ctrl.state.queue_paused);
    assert_eq!(ctrl.state.queue_rows.len(), 2);
    assert_eq!(ctrl.state.queue_rows[0].queue_position, Some(1));
    assert!(!ctrl.state.queue_rows[0].can_move_up);
    assert!(ctrl.state.queue_rows[0].can_move_down);
    assert_eq!(ctrl.state.queue_rows[1].queue_position, Some(2));
    assert!(ctrl.state.queue_rows[1].can_move_up);
    assert!(!ctrl.state.queue_rows[1].can_move_down);
    assert!(ctrl.state.queue_rows[1].waiting_auto_retry);
    assert!(ctrl.state.queue_rows[1].can_retry);

    // Reordering second item to Top dispatches Request::QueueReorder.
    ctrl.queue_reorder("q-second".into(), QueueMoveDirection::Top);
    assert!(ctrl.state.queue_busy);
    assert!(matches!(
        rx.try_recv(),
        Ok(Request::QueueReorder {
            ref id,
            direction: QueueMoveDirection::Top
        }) if id == "q-second"
    ));

    // Resume toggle dispatches Request::QueueSetPaused(false).
    ctrl.state.queue_busy = false;
    ctrl.queue_toggle_pause();
    assert!(ctrl.state.queue_busy);
    assert!(matches!(rx.try_recv(), Ok(Request::QueueSetPaused(false))));
}
