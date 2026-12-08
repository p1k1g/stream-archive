#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod channels_adapter;
mod controller;
mod core_worker;
mod desktop;
mod diagnostic_text;
mod formatting;
mod history_adapter;
mod live_adapter;
mod live_model;
mod maintenance_adapter;
mod native_picker;
mod native_shell;
mod notifications;
mod queue_adapter;
mod settings_adapter;
mod state;
mod storage_adapter;
mod theme;
mod thumbnail_adapter;
mod ui;
mod vod_adapter;

#[cfg(test)]
mod ui_smoke_tests;

use crate::{
    controller::{AppController, DesktopSignal},
    state::Page,
};
use gpui_kit::*;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

pub(crate) fn append_gui_crash_log(entry: &str) {
    let base_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok());
    if let Some(base) = base_dir {
        let log_dir = base.join("log");
        let _ = std::fs::create_dir_all(&log_dir);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("panic.log"))
        {
            use std::io::Write;
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "[unix:{secs}] {entry}\n");
        }
    }
}

fn install_panic_log_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        let backtrace = std::backtrace::Backtrace::force_capture();
        append_gui_crash_log(&format!("thread={name} {info}\n{backtrace}"));
        default_hook(info);
    }));
}

fn persist_current_window_bounds(
    controller: &Entity<AppController>,
    active_window: &Rc<RefCell<Option<AnyWindowHandle>>>,
    cx: &mut App,
) {
    let spec = active_window
        .borrow()
        .and_then(|handle| {
            handle
                .update(cx, |_, window, _| {
                    desktop::capture_window_bounds_spec(window)
                })
                .ok()
        })
        .flatten();
    if let Some(spec) = spec {
        controller.update(cx, |c, _| c.save_window_bounds(spec));
    }
}

fn attached_display_rects(cx: &App) -> Vec<desktop::DisplayRect> {
    cx.displays()
        .into_iter()
        .map(|display| {
            let b = display.bounds();
            desktop::DisplayRect {
                x: f32::from(b.origin.x).round() as i32,
                y: f32::from(b.origin.y).round() as i32,
                width: f32::from(b.size.width).round() as i32,
                height: f32::from(b.size.height).round() as i32,
            }
        })
        .collect()
}

fn restored_window_bounds(controller: &Entity<AppController>, cx: &App) -> WindowBounds {
    let saved_spec = controller.read(cx).state.window_bounds_spec.clone();
    let displays = attached_display_rects(cx);
    if let Some(saved) = desktop::resolve_restored_bounds(saved_spec.as_deref(), &displays) {
        let rect = Bounds::new(
            point(px(saved.x as f32), px(saved.y as f32)),
            size(px(saved.width as f32), px(saved.height as f32)),
        );
        if saved.maximized {
            return WindowBounds::Maximized(rect);
        }
        return WindowBounds::Windowed(rect);
    }
    WindowBounds::Windowed(Bounds::centered(None, size(px(1180.0), px(740.0)), cx))
}

fn open_or_activate_main_window(
    controller: &Entity<AppController>,
    active_window: &Rc<RefCell<Option<AnyWindowHandle>>>,
    cx: &mut App,
) {
    if let Some(handle) = *active_window.borrow() {
        if handle
            .update(cx, |_, window, _| {
                desktop::bring_window_to_foreground(window);
                window.activate_window();
            })
            .is_ok()
        {
            controller.update(cx, |c, cx| {
                c.set_window_visible(true);
                cx.notify();
            });
            return;
        }
        *active_window.borrow_mut() = None;
    }

    let bounds = restored_window_bounds(controller, cx);
    let mut options = gpui_kit::component::TitleBar::window_options();
    options.window_bounds = Some(bounds);
    options.window_min_size = Some(size(px(1000.0), px(650.0)));
    if let Some(tb) = options.titlebar.as_mut() {
        tb.title = Some("Stream Archive".into());
    }
    options.app_id = Some("stream-archive".into());

    let controller_for_view = controller.clone();
    let controller_for_close = controller.clone();
    match gpui_kit::open_window(options, cx, move |window, cx| {
        desktop::apply_native_window_icon(window);
        window.on_window_should_close(cx, move |window, cx| {
            let spec = desktop::capture_window_bounds_spec(window);
            controller_for_close.update(cx, |c, cx| {
                if let Some(spec) = spec {
                    c.save_window_bounds(spec);
                }
                let allow = c.handle_window_close_requested();
                cx.notify();
                allow
            })
        });
        cx.new(|cx| ui::MainView::new(controller_for_view, window, cx))
    }) {
        Ok((handle, _view)) => {
            let _ = handle.update(cx, |_, window, _| {
                desktop::bring_window_to_foreground(window);
                window.activate_window();
            });
            *active_window.borrow_mut() = Some(handle);
            controller.update(cx, |c, cx| {
                c.mark_initial_window_opened();
                c.set_window_visible(true);
                cx.notify();
            });
        }
        Err(err) => {
            append_gui_crash_log(&format!("gpui open_window failed: {err}"));
        }
    }
}

fn main() {
    if stream_archive_server::release_tooling::handle_native_cli_args() {
        return;
    }
    #[cfg(windows)]
    let tray_window_title = {
        let db_path = desktop::resolve_instance_database_path();
        let title = desktop::single_instance_window_title(db_path.as_deref());
        if db_path.is_some() && desktop::windows_tray::try_activate_existing_instance(&title) {
            return;
        }
        title
    };
    install_panic_log_hook();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            theme::configure_theme(cx);

            let controller = cx.new(|_| AppController::start());
            let active_window: Rc<RefCell<Option<AnyWindowHandle>>> = Rc::new(RefCell::new(None));

            #[cfg(windows)]
            let tray = {
                let mut report_init_issue = |crash_entry: String, log_entry: String, err: &str| {
                    append_gui_crash_log(&crash_entry);
                    controller.update(cx, |c, cx| {
                        c.log_desktop_event(log_entry);
                        c.state.desktop_recovery_message = format!(
                            "{} ({err}). 창을 열어 둔 상태로 사용하세요.",
                            desktop::TRAY_INIT_MESSAGE_PREFIX
                        );
                        cx.notify();
                    });
                };
                Rc::new(RefCell::new(
                    match desktop::windows_tray::TrayHost::new(&tray_window_title) {
                        Ok(host) => {
                            if let Some(err) = host.initial_tray_error() {
                                report_init_issue(
                                    format!("TrayHost initial register deferred: {err}"),
                                    format!("[TRAY:WARN] {err}"),
                                    err,
                                );
                            }
                            Some(host)
                        }
                        Err(err) => {
                            report_init_issue(
                                format!("TrayHost::new failed: {err}"),
                                format!("[TRAY:ERR] TrayHost::new failed: {err}"),
                                &err,
                            );
                            None
                        }
                    },
                ))
            };

            controller.update(cx, |c, _| {
                c.wait_initial_snapshot(Duration::from_millis(500));
            });

            #[cfg(windows)]
            let has_tray = tray
                .borrow()
                .as_ref()
                .is_some_and(|t| t.is_tray_available());
            #[cfg(not(windows))]
            let has_tray = false;

            let mut initial_window_decided = false;
            if !has_tray {
                open_or_activate_main_window(&controller, &active_window, cx);
                initial_window_decided = true;
            } else if controller.read(cx).has_initial_startup_decision() {
                if controller.read(cx).should_start_minimized_to_tray() {
                    controller.update(cx, |c, _| {
                        c.set_window_visible(false);
                    });
                } else {
                    open_or_activate_main_window(&controller, &active_window, cx);
                }
                initial_window_decided = true;
            } else {
                // Defer opening the window until the first settings snapshot or startup
                // failure arrives so slow Windows login startup honors GUI_START_MINIMIZED_TRAY.
                controller.update(cx, |c, _| {
                    c.set_window_visible(false);
                });
            }

            let controller_loop = controller.clone();
            let window_loop = active_window.clone();
            #[cfg(windows)]
            let tray_loop = tray.clone();

            cx.spawn(async move |cx: &mut AsyncApp| {
                let startup_started = Instant::now();
                let mut last_status_poll = Instant::now();
                let mut last_bounds_poll = Instant::now();
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;

                    let mut should_break = false;
                    cx.update(|cx| {
                        let (signals, visible, exit_pending) =
                            controller_loop.update(cx, |c, cx| {
                                let changed = c.poll_tick();
                                let signals = c.take_desktop_signals();
                                if changed || !signals.is_empty() {
                                    cx.notify();
                                }
                                (signals, c.is_window_visible(), c.state.desktop_exit_pending)
                            });

                        if !initial_window_decided {
                            let (ready, minimized) = {
                                let ctrl = controller_loop.read(cx);
                                (
                                    ctrl.has_initial_startup_decision(),
                                    ctrl.should_start_minimized_to_tray(),
                                )
                            };
                            if ready || startup_started.elapsed() >= Duration::from_secs(5) {
                                initial_window_decided = true;
                                if !(ready && minimized) {
                                    open_or_activate_main_window(
                                        &controller_loop,
                                        &window_loop,
                                        cx,
                                    );
                                }
                            }
                        }

                        for signal in signals {
                            match signal {
                                DesktopSignal::HideToTray => {
                                    #[cfg(windows)]
                                    let has_tray = tray_loop
                                        .borrow()
                                        .as_ref()
                                        .is_some_and(|t| t.is_tray_available());
                                    #[cfg(not(windows))]
                                    let has_tray = false;

                                    if has_tray {
                                        persist_current_window_bounds(
                                            &controller_loop,
                                            &window_loop,
                                            cx,
                                        );
                                        if let Some(handle) = window_loop.borrow_mut().take() {
                                            let _ = handle.update(cx, |_, w, _| w.remove_window());
                                        }
                                        controller_loop.update(cx, |c, _| {
                                            c.set_window_visible(false);
                                        });
                                    } else {
                                        controller_loop.update(cx, |c, cx| {
                                            c.state.desktop_recovery_message =
                                                desktop::TRAY_HIDE_UNAVAILABLE_MESSAGE.into();
                                            cx.notify();
                                        });
                                    }
                                }
                                DesktopSignal::EnsureWindowVisible => {
                                    initial_window_decided = true;
                                    open_or_activate_main_window(
                                        &controller_loop,
                                        &window_loop,
                                        cx,
                                    );
                                }
                                DesktopSignal::ApplyWindowBounds(spec) => {
                                    let displays = attached_display_rects(cx);
                                    if let Some(saved) =
                                        desktop::resolve_restored_bounds(Some(&spec), &displays)
                                        && let Some(handle) = *window_loop.borrow()
                                    {
                                        let _ = handle.update(cx, |_, window, _| {
                                            desktop::apply_window_bounds(window, saved);
                                        });
                                        last_bounds_poll = Instant::now();
                                    }
                                }
                                DesktopSignal::ExitNow => {
                                    #[cfg(windows)]
                                    {
                                        let _ = tray_loop.borrow_mut().take();
                                    }
                                    if let Some(handle) = window_loop.borrow_mut().take() {
                                        let _ = handle.update(cx, |_, w, _| w.remove_window());
                                    }
                                    cx.quit();
                                    should_break = true;
                                    return;
                                }
                                DesktopSignal::StatusUpdated(_summary) => {
                                    #[cfg(windows)]
                                    if let Some(t) = tray_loop.borrow().as_ref() {
                                        t.update_status(&_summary);
                                    }
                                }
                                DesktopSignal::WatcherStateChanged(_running) => {
                                    #[cfg(windows)]
                                    if let Some(t) = tray_loop.borrow().as_ref() {
                                        t.set_watcher_running(_running);
                                    }
                                }
                                DesktopSignal::DownloadNotice {
                                    completed: _c,
                                    failed: _f,
                                } =>
                                {
                                    #[cfg(windows)]
                                    if let Some(t) = tray_loop.borrow().as_ref() {
                                        t.enqueue_notice(_c, _f);
                                    }
                                }
                                DesktopSignal::TrayAlert {
                                    title: _title,
                                    body: _body,
                                    warning: _warning,
                                } =>
                                {
                                    #[cfg(windows)]
                                    if let Some(t) = tray_loop.borrow().as_ref() {
                                        t.show_alert(&_title, &_body, _warning);
                                    }
                                }
                                DesktopSignal::ClearNotices => {
                                    #[cfg(windows)]
                                    if let Some(t) = tray_loop.borrow().as_ref() {
                                        t.clear_notices();
                                    }
                                }
                            }
                        }

                        #[cfg(windows)]
                        {
                            let poll_outcome = tray_loop.borrow().as_ref().map(|t| t.poll(visible));
                            if let Some(outcome) = poll_outcome {
                                if let Some(log_line) = outcome.diagnostic_log {
                                    controller_loop.update(cx, |c, _| {
                                        c.log_desktop_event(log_line);
                                    });
                                }
                                for ev in outcome.events {
                                    match ev {
                                        desktop::windows_tray::TrayEvent::Open => {
                                            initial_window_decided = true;
                                            open_or_activate_main_window(
                                                &controller_loop,
                                                &window_loop,
                                                cx,
                                            );
                                        }
                                        desktop::windows_tray::TrayEvent::ToggleWatcher => {
                                            controller_loop.update(cx, |c, cx| {
                                                if c.state.live_running {
                                                    c.live_stop();
                                                } else {
                                                    c.live_start();
                                                }
                                                cx.notify();
                                            });
                                        }
                                        desktop::windows_tray::TrayEvent::History => {
                                            initial_window_decided = true;
                                            open_or_activate_main_window(
                                                &controller_loop,
                                                &window_loop,
                                                cx,
                                            );
                                            controller_loop.update(cx, |c, cx| {
                                                c.select_page(Page::History);
                                                c.refresh_history();
                                                cx.notify();
                                            });
                                        }
                                        desktop::windows_tray::TrayEvent::Live => {
                                            initial_window_decided = true;
                                            open_or_activate_main_window(
                                                &controller_loop,
                                                &window_loop,
                                                cx,
                                            );
                                            controller_loop.update(cx, |c, cx| {
                                                c.select_page(Page::Live);
                                                cx.notify();
                                            });
                                        }
                                        desktop::windows_tray::TrayEvent::Exit => {
                                            persist_current_window_bounds(
                                                &controller_loop,
                                                &window_loop,
                                                cx,
                                            );
                                            controller_loop.update(cx, |c, cx| {
                                                c.begin_exit_check();
                                                cx.notify();
                                            });
                                        }
                                        desktop::windows_tray::TrayEvent::ShellRestart
                                        | desktop::windows_tray::TrayEvent::NoticeClosed => {}
                                    }
                                }
                                if outcome.tray_healthy {
                                    controller_loop.update(cx, |c, cx| {
                                        if desktop::clear_tray_recovery_message(
                                            &mut c.state.desktop_recovery_message,
                                        ) {
                                            cx.notify();
                                        }
                                    });
                                }
                                if outcome.force_restore {
                                    initial_window_decided = true;
                                    open_or_activate_main_window(
                                        &controller_loop,
                                        &window_loop,
                                        cx,
                                    );
                                    controller_loop.update(cx, |c, cx| {
                                        c.state.desktop_recovery_message =
                                            desktop::TRAY_RECOVERY_MESSAGE.into();
                                        cx.notify();
                                    });
                                }
                            }
                        }
                        #[cfg(not(windows))]
                        let _ = visible;

                        if visible
                            && !exit_pending
                            && last_bounds_poll.elapsed() >= Duration::from_secs(2)
                        {
                            last_bounds_poll = Instant::now();
                            persist_current_window_bounds(&controller_loop, &window_loop, cx);
                        }

                        if !exit_pending && last_status_poll.elapsed() >= Duration::from_secs(3) {
                            last_status_poll = Instant::now();
                            controller_loop.update(cx, |c, _| c.request_desktop_status());
                        }
                    });

                    if should_break {
                        break;
                    }
                }
            })
            .detach();
        });
}
