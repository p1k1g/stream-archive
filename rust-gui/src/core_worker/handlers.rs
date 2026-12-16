//! Request dispatch handlers executed on `core_worker`'s dedicated worker thread.

use super::{
    Request, Response,
    snapshots::{
        configuration_snapshot, desktop_snapshot, live_status_async, maintenance_snapshot,
        queue_status, read_active_snapshot, read_snapshot, save_channels, selected_parts_label,
        storage_status, vod_analyze_request, vod_status,
    },
    spawn_detached_task,
};
use crate::{live_adapter, native_picker, native_shell};
use std::{collections::BTreeMap, sync::mpsc};
use stream_archive_server::{
    app_core::StreamArchiveCore,
    backup_service::BackupSnapshot,
    history_service::{HistoryEntryKind, HistoryFilter},
    model::{NativeWatcherStatus, VodDownloadRequest},
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum LoopAction {
    Continue,
    Stop,
}

fn send_response(responses: &mpsc::Sender<Response>, response: Response) -> LoopAction {
    if responses.send(response).is_err() {
        LoopAction::Stop
    } else {
        LoopAction::Continue
    }
}

fn spawn_async<F, Fut>(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    responses: &mpsc::Sender<Response>,
    work: F,
) -> LoopAction
where
    F: FnOnce(StreamArchiveCore) -> Fut,
    Fut: std::future::Future<Output = Response> + Send + 'static,
{
    let responses = responses.clone();
    let future = work(core.clone());
    runtime.spawn(async move {
        let _ = responses.send(future.await);
    });
    LoopAction::Continue
}

fn spawn_detached<F, E>(
    responses: &mpsc::Sender<Response>,
    name: &'static str,
    work: F,
    on_spawn_error: E,
) -> LoopAction
where
    F: FnOnce() -> Response + Send + 'static,
    E: FnOnce(String) -> Response,
{
    let responses_clone = responses.clone();
    match spawn_detached_task(name, move || {
        let _ = responses_clone.send(work());
    }) {
        Ok(()) => LoopAction::Continue,
        Err(error) => send_response(responses, on_spawn_error(error)),
    }
}

pub(super) fn handle_request(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    responses: &mpsc::Sender<Response>,
    request: Request,
) -> LoopAction {
    let response = match request {
        Request::Shutdown => return LoopAction::Stop,
        Request::VodThumbnail {
            generation,
            job_id,
            url,
        } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                let image = core.vod_thumbnail(&job_id, &url).await.ok();
                Response::VodThumbnail {
                    generation,
                    url,
                    image,
                }
            });
        }
        Request::Thumbnail {
            token,
            platform,
            account,
            broadcast_id,
            completion_revision,
        } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                let image = core
                    .live_thumbnail(platform, &account, &broadcast_id, completion_revision)
                    .await
                    .ok();
                Response::Thumbnail { token, image }
            });
        }
        Request::DesktopStatus => {
            return spawn_async(core, runtime, responses, |core| async move {
                match desktop_snapshot(&core).await {
                    Ok(snapshot) => Response::DesktopStatus {
                        summary: snapshot.summary,
                        remux_active: snapshot.remux_active,
                    },
                    Err(error) => Response::DesktopStatus {
                        summary: format!("상태 확인 실패: {error}"),
                        remux_active: core.active_remux_count(),
                    },
                }
            });
        }
        Request::PrepareExit => Response::ExitCheck(
            runtime
                .block_on(desktop_snapshot(core))
                .map(|snapshot| snapshot.active),
        ),
        Request::SaveWindowBounds(spec) => {
            let _ = core.save_window_bounds(&spec);
            return LoopAction::Continue;
        }
        #[cfg(any(windows, test))]
        Request::DesktopLog(line) => {
            let logs = core.logs().clone();
            runtime.spawn(async move {
                logs.push(line).await;
            });
            return LoopAction::Continue;
        }
        Request::Refresh => read_active_snapshot(
            core,
            runtime,
            false,
            "진단 정보를 다시 탐색하고 로컬 도구 버전을 확인했습니다. 저장하지 않은 편집 내용은 유지됩니다.",
        ),
        Request::Reload => read_snapshot(
            core,
            true,
            "저장된 설정을 다시 불러왔습니다. 편집 중이던 내용은 취소되었습니다.",
        ),
        Request::RememberClose(action) => Response::RememberedClose(
            runtime
                .block_on(core.update_environment_settings(&BTreeMap::from([(
                    "STREAM_ARCHIVE_CLOSE_ACTION".into(),
                    action.clone(),
                )])))
                .map(|_| action)
                .map_err(|error| format!("닫기 동작 저장 실패: {error:#}")),
        ),
        Request::Save(patch) => handle_save_settings(core, runtime, responses, patch),
        Request::Pick(index, kind, initial) => {
            return spawn_detached(
                responses,
                "native-picker",
                move || match native_picker::pick(kind, &initial) {
                    Ok(path) => Response::Picked(index, path),
                    Err(error) => Response::Error(format!("폴더 선택기 오류: {error}")),
                },
                Response::Error,
            );
        }
        Request::ConfigReload => configuration_snapshot(
            core,
            true,
            true,
            "저장된 채널 및 공급자 인증 정보를 다시 불러왔습니다. 편집 중이던 내용은 취소되었습니다.",
        ),
        Request::ChannelsSave(channels) => save_channels(core, runtime, channels),
        Request::ChannelsExport => {
            let core = core.clone();
            let handle = runtime.handle().clone();
            return spawn_detached(
                responses,
                "channels-export",
                move || match native_picker::pick_json_save("stream-archive-channels.json") {
                    Ok(Some(path)) => match handle
                        .block_on(core.export_channels_to_file(std::path::Path::new(&path)))
                    {
                        Ok(count) => Response::ConfigMessage(format!(
                            "채널 {count}개를 JSON으로 내보냈습니다: {path}"
                        )),
                        Err(error) => {
                            Response::ConfigError(format!("채널 내보내기 실패: {error:#}"))
                        }
                    },
                    Ok(None) => Response::ConfigMessage("채널 내보내기를 취소했습니다.".into()),
                    Err(message) => {
                        Response::ConfigError(format!("파일 저장 선택기 오류: {message}"))
                    }
                },
                Response::ConfigError,
            );
        }
        Request::ChannelsImport => {
            let core = core.clone();
            let handle = runtime.handle().clone();
            return spawn_detached(
                responses,
                "channels-import",
                move || match native_picker::pick_json_open() {
                    Ok(Some(path)) => match handle
                        .block_on(core.import_channels_from_file(std::path::Path::new(&path)))
                    {
                        Ok((_saved, outcome)) => {
                            let msg = if outcome.added == 0 {
                                format!(
                                    "추가할 새 채널이 없습니다 (중복 {}개 건너뜀 · 총 {}개).",
                                    outcome.skipped_duplicates, outcome.total
                                )
                            } else if outcome.skipped_duplicates > 0 {
                                format!(
                                    "채널 {}개를 가져왔습니다 (중복 {}개 건너뜀 · 총 {}개).",
                                    outcome.added, outcome.skipped_duplicates, outcome.total
                                )
                            } else {
                                format!(
                                    "채널 {}개를 가져왔습니다 (총 {}개).",
                                    outcome.added, outcome.total
                                )
                            };
                            configuration_snapshot(&core, true, false, &msg)
                        }
                        Err(error) => {
                            Response::ConfigError(format!("채널 가져오기 실패: {error:#}"))
                        }
                    },
                    Ok(None) => Response::ConfigMessage("채널 가져오기를 취소했습니다.".into()),
                    Err(message) => Response::ConfigError(format!("파일 선택기 오류: {message}")),
                },
                Response::ConfigError,
            );
        }
        Request::ChannelPickOutput {
            index,
            expected,
            initial,
        } => {
            return spawn_detached(
                responses,
                "native-picker",
                move || match native_picker::pick_directory(&initial) {
                    Ok(path) => Response::ChannelPicked {
                        index,
                        expected,
                        path,
                    },
                    Err(message) => Response::ConfigError(message),
                },
                Response::ConfigError,
            );
        }
        Request::ChannelResolve {
            index,
            platform,
            account,
        } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                match core.resolve_channel_name(platform, &account).await {
                    Ok(name) => Response::ChannelResolved {
                        index,
                        account,
                        name,
                    },
                    Err(error) => Response::ConfigError(format!(
                        "채널 이름 조회 실패 {platform}/{account}: {error:#}"
                    )),
                }
            });
        }
        Request::ProviderSave {
            username,
            worker_url,
            telegram_chat_id,
            secrets,
        } => handle_provider_save(
            core,
            runtime,
            username,
            worker_url,
            telegram_chat_id,
            secrets,
        ),
        Request::ClearProviderCredentials(provider) => {
            handle_clear_provider_credentials(core, runtime, provider)
        }
        Request::ClearKickToken => match runtime.block_on(core.clear_kick_token()) {
            Ok(()) => configuration_snapshot(core, false, true, "KICK 인증정보를 삭제했습니다."),
            Err(error) => Response::ConfigError(format!("KICK 인증정보 삭제 실패: {error:#}")),
        },
        Request::ProviderTestSoop => {
            return spawn_async(core, runtime, responses, |core| async move {
                match core.test_soop_auth().await {
                    Ok(message) => Response::ConfigMessage(message),
                    Err(error) => {
                        Response::ConfigError(format!("SOOP / Worker 테스트 실패: {error:#}"))
                    }
                }
            });
        }
        Request::WebhookTest => {
            return spawn_async(core, runtime, responses, |core| async move {
                match core.test_webhook().await {
                    Ok(message) => Response::ConfigMessage(message),
                    Err(error) => {
                        Response::ConfigError(format!("웹훅 테스트 발송 실패: {error:#}"))
                    }
                }
            });
        }
        Request::LiveStatus { poll, generation } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                live_status_async(&core, poll, Some(generation), false).await
            });
        }
        Request::LiveRefresh => {
            return spawn_async(core, runtime, responses, |core| async move {
                live_status_async(&core, false, None, true).await
            });
        }
        Request::StorageLoad { poll, generation } => storage_status(core, poll, generation),
        Request::LiveStart => live_watcher_response(
            runtime.block_on(core.start_watcher()),
            "LIVE Watcher를 시작했습니다",
            "Watcher 시작 실패",
        ),
        Request::LiveStop => live_watcher_response(
            runtime.block_on(core.stop_watcher()),
            "LIVE Watcher를 중지했습니다",
            "Watcher 중지 실패",
        ),
        Request::LiveAction { target, action } => {
            return handle_live_action(core, runtime, responses, target, action);
        }
        Request::LivePassword { target, password } => {
            handle_live_password(core, runtime, target, password)
        }
        Request::VodStatus { poll } => vod_status(core, runtime, poll),
        Request::VodAnalyze { url } => {
            match runtime.block_on(core.analyze_vod(vod_analyze_request(url))) {
                Ok(status) => Response::Vod {
                    status,
                    message: Some("VOD 분석을 시작했습니다".into()),
                    poll: false,
                },
                Err(error) => Response::VodError {
                    message: format!("VOD 분석을 시작하지 못했습니다: {error:#}"),
                    poll: false,
                },
            }
        }
        Request::VodPickOutput { initial } => {
            return spawn_detached(
                responses,
                "native-picker",
                move || match native_picker::pick_directory(&initial) {
                    Ok(path) => Response::VodPicked(path),
                    Err(error) => Response::VodError {
                        message: format!("VOD 출력 폴더 선택기 오류: {error}"),
                        poll: false,
                    },
                },
                |message| Response::VodError {
                    message,
                    poll: false,
                },
            );
        }
        Request::VodDownload(req) => handle_vod_download(core, runtime, req),
        Request::VodCancel => match runtime.block_on(core.cancel_vod()) {
            Ok(status) => Response::Vod {
                status,
                message: Some("VOD 작업 취소를 완료했습니다".into()),
                poll: false,
            },
            Err(error) => Response::VodError {
                message: format!("VOD 작업 취소 실패: {error:#}"),
                poll: false,
            },
        },
        Request::QueueStatus { poll } => queue_status(core, runtime, poll),
        Request::QueueEnqueue(req) => handle_queue_enqueue(core, runtime, req),
        Request::QueueEnqueueBatch {
            urls,
            quality,
            output_directory,
            merge,
        } => handle_queue_enqueue_batch(core, runtime, urls, quality, output_directory, merge),
        Request::QueueAction { id, action } => handle_queue_action(core, runtime, id, action),
        Request::QueueClearCompleted => handle_queue_clear_completed(core, runtime),
        Request::QueueRetryFailed => handle_queue_retry_failed(core, runtime),
        Request::QueueSetPaused(paused) => handle_queue_set_paused(core, runtime, paused),
        Request::QueueReorder { id, direction } => {
            handle_queue_reorder(core, runtime, id, direction)
        }
        Request::HistoryLoad { filter, view } => handle_history_load(core, filter, view),
        Request::HistoryDelete {
            kind,
            id,
            delete_file,
            filter,
            view,
        } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                handle_history_delete(&core, kind, id, delete_file, filter, view).await
            });
        }
        Request::HistoryClearFailed {
            scope,
            filter,
            view,
        } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                handle_history_clear_failed(&core, scope, filter, view).await
            });
        }
        Request::MaintenanceLoad { active_tools } => maintenance_snapshot(
            core,
            runtime,
            active_tools,
            if active_tools {
                "관리 상태를 다시 탐색하고 로컬 도구 버전을 확인했습니다"
            } else {
                "백업 목록과 관리 상태를 새로고침했습니다"
            },
        ),
        Request::BackupPickDirectory { initial } => {
            return spawn_detached(
                responses,
                "native-picker",
                move || match native_picker::pick_directory(&initial) {
                    Ok(path) => Response::MaintenancePicked(path),
                    Err(error) => Response::MaintenanceError {
                        message: format!("백업 폴더 선택기 오류: {error}"),
                        poll: false,
                    },
                },
                |message| Response::MaintenanceError {
                    message,
                    poll: false,
                },
            );
        }
        Request::BackupSave { policy, directory } => maintenance_response(
            core,
            runtime,
            runtime.block_on(core.update_backup_policy(&policy, directory.as_deref())),
            "백업 정책을 canonical SQLite에 저장했습니다.",
            "백업 정책을 저장하지 못했습니다",
        ),
        Request::BackupCreate => maintenance_response(
            core,
            runtime,
            runtime.block_on(core.create_manual_backup()),
            "수동 백업을 생성하고 검증했습니다.",
            "수동 백업 실패",
        ),
        Request::BackupRestore { file_name } => {
            handle_backup_restore(core, runtime, responses, file_name)
        }
        Request::LogsLoad { poll } => Response::Logs {
            lines: runtime.block_on(core.runtime_logs(200)),
            poll,
        },
        Request::LogsClear => {
            runtime.block_on(core.clear_runtime_logs());
            Response::LogsCleared
        }
        Request::OpenLiveFolder(file_path) => {
            return spawn_detached(
                responses,
                "native-shell",
                move || {
                    Response::LiveFolderOpened(native_shell::open_containing_directory(&file_path))
                },
                |err| Response::LiveFolderOpened(Err(err)),
            );
        }
        Request::OpenMediaFile(file_path) => {
            return spawn_detached(
                responses,
                "native-shell",
                move || Response::MediaFileOpened(native_shell::open_media_file(&file_path)),
                |err| Response::MediaFileOpened(Err(err)),
            );
        }
        Request::OpenLiveStream { platform, account } => {
            return spawn_detached(
                responses,
                "native-shell",
                move || {
                    Response::LiveStreamOpened(native_shell::open_provider_url(&platform, &account))
                },
                |err| Response::LiveStreamOpened(Err(err)),
            );
        }
        Request::OpenLogsFolder => return handle_open_logs_folder(core, responses),
        Request::OpenReleaseUrl(url) => {
            return spawn_detached(
                responses,
                "native-shell",
                move || Response::ReleaseUrlOpened(native_shell::open_release_url(&url)),
                |err| Response::ReleaseUrlOpened(Err(err)),
            );
        }
        Request::CheckUpdates { manual } => {
            return spawn_async(core, runtime, responses, move |core| async move {
                let result = core
                    .check_latest_release()
                    .await
                    .map_err(|e| format!("{e:#}"));
                Response::UpdateCheck { manual, result }
            });
        }
        Request::SetWindowsStartup(enabled) => {
            return spawn_detached(
                responses,
                "windows-startup",
                move || {
                    Response::WindowsStartup(crate::desktop::windows_startup::set_enabled(enabled))
                },
                |err| Response::WindowsStartup(Err(err)),
            );
        }
    };
    send_response(responses, response)
}

fn handle_save_settings(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    responses: &mpsc::Sender<Response>,
    patch: BTreeMap<String, String>,
) -> Response {
    match runtime.block_on(core.update_environment_settings(&patch)) {
        Ok(_) => {
            if patch.contains_key("STREAM_ARCHIVE_DOWNLOAD_NOTIFICATIONS") {
                let _ = responses.send(Response::ClearNotices);
            }
            read_snapshot(
                core,
                true,
                "canonical SQLite에 저장했습니다. 진행 중인 녹화는 현재 설정을 그대로 유지합니다.",
            )
        }
        Err(error) => Response::Error(format!("저장 실패: {error:#}")),
    }
}

fn handle_provider_save(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    username: String,
    worker_url: String,
    telegram_chat_id: String,
    secrets: BTreeMap<String, String>,
) -> Response {
    let settings = BTreeMap::from([
        ("SOOP_USERNAME".into(), username),
        ("CLOUDFLARE_WORKER_URL".into(), worker_url),
        ("TELEGRAM_CHAT_ID".into(), telegram_chat_id),
    ]);
    match runtime.block_on(core.update_provider_configuration(&settings, &secrets)) {
        Ok(_) => configuration_snapshot(
            core,
            false,
            true,
            "서비스 연결 및 웹훅 인증정보를 저장했습니다. 비밀 값은 암호화 상태로 유지되며 UI로 다시 읽어오지 않습니다.",
        ),
        Err(error) => {
            Response::ConfigError(format!("서비스 연결 정보를 저장하지 못했습니다: {error:#}"))
        }
    }
}

fn handle_clear_provider_credentials(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    provider: String,
) -> Response {
    match runtime.block_on(core.clear_provider_credentials(&provider)) {
        Ok(()) => configuration_snapshot(
            core,
            false,
            true,
            &format!("{provider} 인증정보를 삭제했습니다."),
        ),
        Err(error) => Response::ConfigError(format!(
            "{provider} 인증정보 삭제가 완료되지 않았습니다. 삭제를 다시 시도하세요: {error:#}"
        )),
    }
}

fn live_watcher_response(
    result: Result<NativeWatcherStatus, impl std::fmt::Display>,
    ok_message: &'static str,
    err_prefix: &'static str,
) -> Response {
    match result {
        Ok(status) => Response::Live {
            generation: None,
            status,
            refresh_thumbnails: false,
            message: Some(ok_message.into()),
            poll: false,
        },
        Err(error) => Response::LiveError {
            message: format!("{err_prefix}: {error:#}"),
            poll: false,
        },
    }
}

fn handle_live_action(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    responses: &mpsc::Sender<Response>,
    target: String,
    action: String,
) -> LoopAction {
    let Some(action) = live_adapter::validated_action(&action) else {
        let _ = responses.send(Response::LiveError {
            message: "지원하지 않는 LIVE 채널 작업입니다".into(),
            poll: false,
        });
        return LoopAction::Continue;
    };
    let response = match runtime.block_on(core.channel_action(target, action)) {
        Ok(()) => match runtime.block_on(core.watcher_status()) {
            Ok(status) => Response::Live {
                generation: None,
                status,
                refresh_thumbnails: false,
                message: Some(match action {
                    "stop" => "현재 방송은 방송이 바뀔 때까지 제외됩니다".into(),
                    "resume" => "채널 모니터링을 재개했습니다".into(),
                    _ => "채널 다시 확인을 요청했습니다".into(),
                }),
                poll: false,
            },
            Err(error) => Response::LiveError {
                message: format!("작업은 성공했지만 상태 새로고침에 실패했습니다: {error:#}"),
                poll: false,
            },
        },
        Err(error) => Response::LiveError {
            message: format!("채널 작업 실패: {error:#}"),
            poll: false,
        },
    };
    send_response(responses, response)
}

fn handle_live_password(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    target: String,
    password: String,
) -> Response {
    match runtime.block_on(core.channel_password(target, password)) {
        Ok(()) => match runtime.block_on(core.watcher_status()) {
            Ok(status) => Response::Live {
                generation: None,
                status,
                refresh_thumbnails: false,
                message: Some("비밀번호를 메모리에 전달하고 채널 다시 확인을 요청했습니다".into()),
                poll: false,
            },
            Err(error) => Response::LiveError {
                message: format!("비밀번호는 적용됐지만 상태 새로고침에 실패했습니다: {error:#}"),
                poll: false,
            },
        },
        Err(error) => Response::LiveError {
            message: format!("비밀번호를 적용하지 못했습니다: {error:#}"),
            poll: false,
        },
    }
}

fn handle_vod_download(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    req: VodDownloadRequest,
) -> Response {
    let selected_parts = selected_parts_label(&req.parts);
    match runtime.block_on(core.download_vod(req)) {
        Ok(status) => Response::Vod {
            status,
            message: Some(format!(
                "VOD 다운로드를 시작했습니다 · 선택한 PART: {selected_parts}"
            )),
            poll: false,
        },
        Err(error) => Response::VodError {
            message: format!("VOD 다운로드를 시작하지 못했습니다: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_enqueue(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    req: VodDownloadRequest,
) -> Response {
    let selected_parts = selected_parts_label(&req.parts);
    match runtime.block_on(core.enqueue_vod(req)) {
        Ok(item) => match runtime.block_on(core.queue_snapshot()) {
            Ok(snapshot) => Response::Queue {
                snapshot,
                message: Some(format!(
                    "VOD 작업을 대기열에 추가했습니다 {} · 선택한 PART: {selected_parts}",
                    item.id
                )),
                poll: false,
            },
            Err(error) => Response::QueueError {
                message: format!("작업은 대기열에 추가됐지만 새로고침에 실패했습니다: {error:#}"),
                poll: false,
            },
        },
        Err(error) => Response::QueueError {
            message: format!("대기열 추가 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_enqueue_batch(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    urls: Vec<String>,
    quality: String,
    output_directory: String,
    merge: bool,
) -> Response {
    match runtime.block_on(core.enqueue_vod_batch(&urls, &quality, &output_directory, merge)) {
        Ok(result) => {
            let mut parts = vec![format!("{}건 대기열에 등록했습니다", result.enqueued)];
            if result.skipped_duplicates > 0 {
                parts.push(format!("중복 {}건 제외", result.skipped_duplicates));
            }
            if !result.failures.is_empty() {
                let first_err = result
                    .failures
                    .first()
                    .map(|(_, reason)| reason.as_str())
                    .unwrap_or("");
                parts.push(format!("실패 {}건 ({first_err})", result.failures.len()));
            }
            Response::QueueBatch {
                snapshot: result.snapshot,
                message: parts.join(" · "),
                clear_input: result.failures.is_empty(),
            }
        }
        Err(error) => Response::QueueError {
            message: format!("일괄 대기열 등록 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_action(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    id: String,
    action: String,
) -> Response {
    let result = match action.as_str() {
        "cancel" => runtime.block_on(core.cancel_queue_item(&id)),
        "retry" => runtime.block_on(core.retry_queue_item(&id)),
        "remove" => runtime.block_on(core.remove_queue_item(&id)),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("지원하지 않는 대기열 작업: {action}"),
        )
        .into()),
    };
    match result {
        Ok(snapshot) => Response::Queue {
            snapshot,
            message: Some(format!(
                "대기열 작업 완료: {}",
                match action.as_str() {
                    "cancel" => "취소",
                    "retry" => "재시도",
                    "remove" => "삭제",
                    _ => action.as_str(),
                }
            )),
            poll: false,
        },
        Err(error) => Response::QueueError {
            message: format!("대기열 작업 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_clear_completed(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
) -> Response {
    match runtime.block_on(core.clear_completed_queue_items()) {
        Ok((removed, snapshot)) => Response::Queue {
            snapshot,
            message: Some(if removed > 0 {
                format!("완료·취소 항목 {removed}건을 대기열에서 정리했습니다.")
            } else {
                "정리할 완료·취소 항목이 없습니다.".into()
            }),
            poll: false,
        },
        Err(error) => Response::QueueError {
            message: format!("완료 항목 정리 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_retry_failed(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
) -> Response {
    match runtime.block_on(core.retry_failed_queue_items()) {
        Ok((retried, snapshot)) => Response::Queue {
            snapshot,
            message: Some(if retried > 0 {
                format!("실패·중단 항목 {retried}건을 재시도 대기열에 등록했습니다.")
            } else {
                "재시도할 실패·중단 항목이 없습니다.".into()
            }),
            poll: false,
        },
        Err(error) => Response::QueueError {
            message: format!("실패 항목 일괄 재시도 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_set_paused(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    paused: bool,
) -> Response {
    match runtime.block_on(core.set_queue_paused(paused)) {
        Ok(snapshot) => Response::Queue {
            snapshot,
            message: Some(if paused {
                "대기열을 일시정지했습니다. 현재 진행 중인 작업이 끝나면 다음 항목을 시작하지 않습니다."
                    .into()
            } else {
                "대기열을 재개했습니다.".into()
            }),
            poll: false,
        },
        Err(error) => Response::QueueError {
            message: format!("대기열 상태 변경 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_queue_reorder(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    id: String,
    direction: stream_archive_server::model::QueueMoveDirection,
) -> Response {
    match runtime.block_on(core.reorder_queue_item(&id, direction)) {
        Ok(snapshot) => Response::Queue {
            snapshot,
            message: Some("대기열 순서를 변경했습니다.".into()),
            poll: false,
        },
        Err(error) => Response::QueueError {
            message: format!("대기열 순서 변경 실패: {error:#}"),
            poll: false,
        },
    }
}

fn handle_history_load(core: &StreamArchiveCore, filter: HistoryFilter, view: String) -> Response {
    match core.history(&filter) {
        Ok(history) => Response::History {
            history,
            view,
            message: Some("기록을 새로고침했습니다".into()),
        },
        Err(error) => Response::HistoryError(format!("기록 새로고침 실패: {error:#}")),
    }
}

fn reload_history_after_mutation(
    core: &StreamArchiveCore,
    filter: &HistoryFilter,
    view: String,
    ok_message: String,
) -> Response {
    match core.history(filter) {
        Ok(history) => Response::History {
            history,
            view,
            message: Some(ok_message),
        },
        Err(error) => {
            Response::HistoryError(format!("{ok_message} 다만 목록 새로고침 실패: {error:#}"))
        }
    }
}

async fn handle_history_delete(
    core: &StreamArchiveCore,
    kind: HistoryEntryKind,
    id: String,
    delete_file: bool,
    filter: HistoryFilter,
    view: String,
) -> Response {
    match core.delete_history_entry(kind, &id, delete_file).await {
        Ok(outcome) => {
            let message = if outcome.deleted_file {
                "기록과 미디어 파일을 삭제했습니다.".into()
            } else if let Some(warning) = outcome.file_warning {
                format!("기록을 삭제했습니다. ({warning})")
            } else {
                "선택한 기록을 삭제했습니다.".into()
            };
            reload_history_after_mutation(core, &filter, view, message)
        }
        Err(error) => Response::HistoryError(format!("기록 삭제 실패: {error:#}")),
    }
}

async fn handle_history_clear_failed(
    core: &StreamArchiveCore,
    scope: Option<HistoryEntryKind>,
    filter: HistoryFilter,
    view: String,
) -> Response {
    match core.clear_failed_history(scope).await {
        Ok(removed) => {
            let message = if removed == 0 {
                "정리할 실패·중단 기록이 없습니다.".into()
            } else {
                format!("실패·중단 기록 {removed}건을 정리했습니다.")
            };
            reload_history_after_mutation(core, &filter, view, message)
        }
        Err(error) => Response::HistoryError(format!("실패 기록 정리 실패: {error:#}")),
    }
}

fn maintenance_response(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    result: Result<BackupSnapshot, impl std::fmt::Display>,
    ok_message: &'static str,
    err_prefix: &'static str,
) -> Response {
    match result {
        Ok(snapshot) => Response::Maintenance {
            snapshot,
            diagnostics: core.diagnostics(),
            logs: runtime.block_on(core.runtime_logs(200)),
            message: ok_message.into(),
        },
        Err(error) => Response::MaintenanceError {
            message: format!("{err_prefix}: {error:#}"),
            poll: false,
        },
    }
}

fn handle_backup_restore(
    core: &StreamArchiveCore,
    runtime: &tokio::runtime::Runtime,
    responses: &mpsc::Sender<Response>,
    file_name: String,
) -> Response {
    match runtime.block_on(core.restore_backup(&file_name)) {
        Ok(outcome) => {
            let _ = responses.send(Response::ClearNotices);
            let _ = responses.send(read_snapshot(
                core,
                true,
                "DB를 복원하고 canonical SQLite에서 설정을 다시 불러왔습니다.",
            ));
            let _ = responses.send(configuration_snapshot(
                core,
                true,
                true,
                "DB를 복원하고 채널 및 서비스 연결 정보를 다시 불러왔습니다.",
            ));
            let _ = responses.send(queue_status(core, runtime, false));
            if let Ok(history) = core.history(&HistoryFilter::default()) {
                let _ = responses.send(Response::History {
                    history,
                    view: "ALL".into(),
                    message: Some("복원 후 기록을 다시 불러왔습니다".into()),
                });
            }
            let mut message = format!(
                "복원 완료: {}. 안전 백업: {}. Watcher는 중지 상태를 유지합니다.",
                outcome.restored.file_name, outcome.safety_backup.file_name
            );
            if let Some(warning) = outcome.cleanup_warning {
                message.push_str(&format!(" 백업 정리 실패: {warning}"));
            }
            match maintenance_snapshot(core, runtime, false, message.as_str()) {
                Response::MaintenanceError { message: err, poll } => Response::MaintenanceError {
                    message: format!("{message} {err}"),
                    poll,
                },
                response => response,
            }
        }
        Err(error) => Response::MaintenanceError {
            message: format!("복원이 차단되었거나 실패했습니다: {error:#}"),
            poll: false,
        },
    }
}

fn handle_open_logs_folder(
    core: &StreamArchiveCore,
    responses: &mpsc::Sender<Response>,
) -> LoopAction {
    let target = core.logs_dir().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.join("log")))
    });
    let dir = match target {
        Some(dir) => match std::fs::create_dir_all(&dir) {
            Ok(()) => dir.display().to_string(),
            Err(err) => {
                return send_response(
                    responses,
                    Response::LogsFolderOpened(Err(format!(
                        "로그 폴더를 생성할 수 없습니다: {err}"
                    ))),
                );
            }
        },
        None => {
            return send_response(
                responses,
                Response::LogsFolderOpened(Err("로그 폴더 경로를 확인할 수 없습니다.".into())),
            );
        }
    };
    spawn_detached(
        responses,
        "native-shell",
        move || Response::LogsFolderOpened(native_shell::open_containing_directory(&dir)),
        |err| Response::LogsFolderOpened(Err(err)),
    )
}
