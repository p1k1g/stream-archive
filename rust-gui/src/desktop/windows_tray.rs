//! A hidden top-level window receives TaskbarCreated broadcasts. Message-only
//! windows do not. Wndproc only forwards presentation events, never core commands.
use crate::{
    desktop::{TrayEnsureOutcome, TrayRecovery},
    notifications::{NoticeQueue, Summary},
};
use std::{
    cell::{Cell, RefCell},
    sync::mpsc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_SUCCESS, ERROR_TIMEOUT, GetLastError, HWND, LPARAM, LRESULT, POINT, SetLastError,
            WPARAM,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME,
                NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT,
                NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

const TRAY_WINDOW_CLASS: PCWSTR = w!("StreamArchiveTrayWindow");
const CALLBACK: u32 = WM_APP + 24;
const ACTIVATE_INSTANCE: u32 = WM_APP + 25;
const ACTIVATE_ACK: isize = 0x5341;
const PERIODIC_ENSURE_INTERVAL: Duration = Duration::from_secs(15);
const TRAY_DIAGNOSTIC_LOG_COOLDOWN: Duration = Duration::from_secs(60);
const OPEN: usize = 1;
const EXIT: usize = 2;
const TOGGLE_WATCHER: usize = 4;

/// If an instance owning the same canonical database already has a live tray/IPC window,
/// grant it foreground permission and request that it open/focus its main window.
pub fn try_activate_existing_instance(window_title: &str) -> bool {
    let title = HSTRING::from(window_title);
    unsafe {
        let Ok(hwnd) = FindWindowW(TRAY_WINDOW_CLASS, &title) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let mut result = 0usize;
        let sent = SendMessageTimeoutW(
            hwnd,
            ACTIVATE_INSTANCE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            2000,
            Some(&mut result),
        );
        sent.0 != 0 && result == ACTIVATE_ACK as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EnsureReport {
    outcome: TrayEnsureOutcome,
    modify_error: u32,
    add_error: u32,
    shell_present: bool,
}

pub struct TrayPollOutcome {
    pub events: Vec<TrayEvent>,
    pub force_restore: bool,
    pub tray_healthy: bool,
    pub diagnostic_log: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BalloonTarget {
    History,
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Open,
    Exit,
    ToggleWatcher,
    ShellRestart,
    History,
    Live,
    NoticeClosed,
}

struct State {
    hwnd: HWND,
    icon: HICON,
    taskbar_created: u32,
    events: mpsc::Sender<TrayEvent>,
    status: RefCell<String>,
    watcher_running: Cell<bool>,
    notices: RefCell<NoticeQueue>,
    notice_visible: Cell<bool>,
    balloon_target: Cell<BalloonTarget>,
}

impl State {
    fn data(&self, tooltip: &str) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: CALLBACK,
            hIcon: self.icon,
            ..Default::default()
        };
        for (dest, src) in data.szTip.iter_mut().take(127).zip(tooltip.encode_utf16()) {
            *dest = src;
        }
        data
    }

    fn show_balloon(&self, title: &str, body: &str, warning: bool, target: BalloonTarget) -> bool {
        let mut data = self.data("");
        data.uFlags = NIF_INFO;
        data.dwInfoFlags =
            (if warning { NIIF_WARNING } else { NIIF_INFO }) | NIIF_RESPECT_QUIET_TIME;
        for (dest, src) in data
            .szInfoTitle
            .iter_mut()
            .take(63)
            .zip(title.encode_utf16())
        {
            *dest = src;
        }
        for (dest, src) in data.szInfo.iter_mut().take(255).zip(body.encode_utf16()) {
            *dest = src;
        }
        self.balloon_target.set(target);
        let shown = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() };
        self.notice_visible.set(shown);
        shown
    }

    fn show_notice(&self, summary: Summary) -> bool {
        let title = if summary.failed > 0 {
            "Stream Archive 다운로드 결과"
        } else {
            "Stream Archive 다운로드 완료"
        };
        let body = format!(
            "VOD 완료 {}건 · 실패 {}건\n클릭하면 History에서 결과를 확인합니다.",
            summary.completed, summary.failed
        );
        self.show_balloon(title, &body, summary.failed > 0, BalloonTarget::History)
    }

    fn clear_notice(&self) {
        self.notices.borrow_mut().clear();
        if self.notice_visible.replace(false) {
            let mut data = self.data("");
            data.uFlags = NIF_INFO;
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    fn ensure(&self, tooltip: &str) -> EnsureReport {
        let data = self.data(tooltip);
        // Verify the icon still exists, or re-add it after Explorer restarts.
        unsafe {
            SetLastError(ERROR_SUCCESS);
            if Shell_NotifyIconW(NIM_MODIFY, &data).as_bool() {
                return EnsureReport {
                    outcome: TrayEnsureOutcome::Registered,
                    modify_error: 0,
                    add_error: 0,
                    shell_present: true,
                };
            }
            let modify_error = GetLastError().0;
            let shell_present = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
                .map(|hwnd| !hwnd.0.is_null())
                .unwrap_or(false);
            if modify_error == ERROR_TIMEOUT.0 {
                return EnsureReport {
                    outcome: TrayEnsureOutcome::Transient,
                    modify_error,
                    add_error: 0,
                    shell_present,
                };
            }
            SetLastError(ERROR_SUCCESS);
            if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                return EnsureReport {
                    outcome: TrayEnsureOutcome::Registered,
                    modify_error,
                    add_error: 0,
                    shell_present: true,
                };
            }
            let add_error = GetLastError().0;
            let outcome = if add_error == ERROR_TIMEOUT.0 {
                TrayEnsureOutcome::Transient
            } else {
                TrayEnsureOutcome::Failed
            };
            EnsureReport {
                outcome,
                modify_error,
                add_error,
                shell_present,
            }
        }
    }
}

pub struct TrayHost {
    state: *mut State,
    receiver: mpsc::Receiver<TrayEvent>,
    recovery: RefCell<TrayRecovery>,
    last_ensure: Cell<Instant>,
    tray_available: Cell<bool>,
    had_tray_issue: Cell<bool>,
    last_diagnostic_log: Cell<Option<Instant>>,
    last_tooltip: RefCell<String>,
    initial_tray_error: Option<String>,
}

impl TrayHost {
    fn state(&self) -> &State {
        // SAFETY: `self.state` is allocated with `Box::into_raw` in `TrayHost::new` and only
        // freed in `Drop` after `GWLP_USERDATA` is cleared and the hidden window is destroyed.
        unsafe { &*self.state }
    }

    pub fn new(window_title: &str) -> Result<Self, String> {
        Self::new_internal(window_title, true)
    }

    fn new_internal(window_title: &str, register_icon: bool) -> Result<Self, String> {
        let (events, receiver) = mpsc::channel();
        unsafe {
            let module = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: module.into(),
                lpszClassName: TRAY_WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let title = HSTRING::from(window_title);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                TRAY_WINDOW_CLASS,
                &title,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module.into()),
                None,
            )
            .map_err(|e| e.to_string())?;
            let icon = if register_icon {
                match LoadImageW(
                    Some(module.into()),
                    PCWSTR(std::ptr::without_provenance(1)),
                    IMAGE_ICON,
                    32,
                    32,
                    IMAGE_FLAGS(0),
                ) {
                    Ok(handle) => HICON(handle.0),
                    Err(error) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(error.to_string());
                    }
                }
            } else {
                HICON::default()
            };
            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            if taskbar_created == 0 {
                if !icon.0.is_null() {
                    let _ = DestroyIcon(icon);
                }
                let _ = DestroyWindow(hwnd);
                return Err("TaskbarCreated message registration failed".into());
            }
            let state = Box::into_raw(Box::new(State {
                hwnd,
                icon,
                taskbar_created,
                status: RefCell::new("상태 확인 중".into()),
                watcher_running: Cell::new(false),
                notices: RefCell::new(NoticeQueue::default()),
                notice_visible: Cell::new(false),
                balloon_target: Cell::new(BalloonTarget::History),
                events,
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            let mut host = Self {
                state,
                receiver,
                recovery: RefCell::new(TrayRecovery::default()),
                last_ensure: Cell::new(Instant::now()),
                tray_available: Cell::new(false),
                had_tray_issue: Cell::new(false),
                last_diagnostic_log: Cell::new(None),
                last_tooltip: RefCell::new(String::new()),
                initial_tray_error: None,
            };
            if register_icon {
                let initial = host.state().ensure("Stream Archive");
                if initial.outcome == TrayEnsureOutcome::Registered {
                    host.tray_available.set(true);
                    *host.last_tooltip.borrow_mut() = "Stream Archive".into();
                } else {
                    host.had_tray_issue.set(true);
                    host.initial_tray_error = Some(format!(
                        "Windows 트레이 아이콘 등록 실패 (modify_err={}, add_err={}, shell_present={})",
                        initial.modify_error, initial.add_error, initial.shell_present
                    ));
                }
            }
            Ok(host)
        }
    }

    pub fn is_tray_available(&self) -> bool {
        self.tray_available.get()
    }

    pub fn initial_tray_error(&self) -> Option<&str> {
        self.initial_tray_error.as_deref()
    }

    fn should_emit_diagnostic_log(&self, now: Instant) -> bool {
        let should = self
            .last_diagnostic_log
            .get()
            .is_none_or(|last| now.duration_since(last) >= TRAY_DIAGNOSTIC_LOG_COOLDOWN);
        if should {
            self.last_diagnostic_log.set(Some(now));
        }
        should
    }

    pub fn update_status(&self, summary: &str) {
        let mut status = self.state().status.borrow_mut();
        let status_changed = *status != summary;
        if status_changed {
            *status = summary.to_string();
        }
        drop(status);
        let tooltip = format!("Stream Archive — {summary}");
        if !status_changed && self.tray_available.get() && *self.last_tooltip.borrow() == tooltip {
            return;
        }
        let report = self.state().ensure(&tooltip);
        if report.outcome == TrayEnsureOutcome::Registered {
            self.tray_available.set(true);
            *self.last_tooltip.borrow_mut() = tooltip;
        }
    }

    pub fn set_watcher_running(&self, running: bool) {
        self.state().watcher_running.set(running);
    }

    pub fn show_alert(&self, title: &str, body: &str, warning: bool) {
        let _ = self
            .state()
            .show_balloon(title, body, warning, BalloonTarget::Live);
    }

    pub fn enqueue_notice(&self, completed: usize, failed: usize) {
        self.state().notices.borrow_mut().add(
            Summary {
                completed: i32::try_from(completed).unwrap_or(i32::MAX),
                failed: i32::try_from(failed).unwrap_or(i32::MAX),
            },
            Instant::now(),
        );
    }

    pub fn clear_notices(&self) {
        self.state().clear_notice();
    }

    /// Drains Win32 tray events and processes periodic balloon / Explorer-restart recovery.
    pub fn poll(&self, window_visible: bool) -> TrayPollOutcome {
        let mut out = Vec::new();
        let mut saw_restart = false;
        while let Ok(ev) = self.receiver.try_recv() {
            match ev {
                TrayEvent::NoticeClosed => {
                    self.state().notice_visible.set(false);
                    self.state().notices.borrow_mut().closed();
                }
                TrayEvent::ShellRestart => {
                    saw_restart = true;
                }
                other => out.push(other),
            }
        }

        let now = Instant::now();
        let notice = self.state().notices.borrow_mut().take(now);
        if let Some(summary) = notice {
            let _ = self.state().show_notice(summary);
        }

        let mut force_restore = false;
        let mut tray_healthy = false;
        let mut diagnostic_log = None;
        if saw_restart || now.duration_since(self.last_ensure.get()) >= PERIODIC_ENSURE_INTERVAL {
            self.last_ensure.set(now);
            let status = self.state().status.borrow().clone();
            let tooltip = format!("Stream Archive — {status}");
            let report = self.state().ensure(&tooltip);
            let should_restore = self
                .recovery
                .borrow_mut()
                .record(report.outcome, window_visible);
            match report.outcome {
                TrayEnsureOutcome::Registered => {
                    self.tray_available.set(true);
                    *self.last_tooltip.borrow_mut() = tooltip;
                    tray_healthy = true;
                    if self.had_tray_issue.replace(false) {
                        self.last_diagnostic_log.set(None);
                        diagnostic_log = Some(format!(
                            "[TRAY:INFO] Windows 트레이 아이콘 연결이 정상 복구되었습니다 (restart={saw_restart})."
                        ));
                    }
                }
                TrayEnsureOutcome::Transient => {
                    self.had_tray_issue.set(true);
                    if self.should_emit_diagnostic_log(now) {
                        diagnostic_log = Some(format!(
                            "[TRAY:WARN] Windows 트레이 확인이 일시적으로 시간 초과되었습니다 (modify_err={}, add_err={}, shell_present={}, restart={saw_restart}, visible={window_visible}). 창 상태는 유지합니다.",
                            report.modify_error, report.add_error, report.shell_present
                        ));
                    }
                }
                TrayEnsureOutcome::Failed => {
                    self.tray_available.set(false);
                    self.had_tray_issue.set(true);
                    let failures = self.recovery.borrow().failures();
                    if should_restore {
                        force_restore = true;
                        self.last_diagnostic_log.set(Some(now));
                        diagnostic_log = Some(format!(
                            "[TRAY:WARN] Windows 트레이 복구가 연속 실패해 창을 다시 표시합니다 (failures={failures}, modify_err={}, add_err={}, shell_present={}, restart={saw_restart}).",
                            report.modify_error, report.add_error, report.shell_present
                        ));
                    } else if self.should_emit_diagnostic_log(now) {
                        diagnostic_log = Some(format!(
                            "[TRAY:WARN] Windows 트레이 아이콘 확인 실패 (failures={failures}/3, modify_err={}, add_err={}, shell_present={}, restart={saw_restart}, visible={window_visible}).",
                            report.modify_error, report.add_error, report.shell_present
                        ));
                    }
                }
            }
        }

        TrayPollOutcome {
            events: out,
            force_restore,
            tray_healthy,
            diagnostic_log,
        }
    }
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        unsafe {
            let state = &*self.state;
            let hwnd = state.hwnd;
            let icon = state.icon;
            // Clear GWLP_USERDATA before Shell_NotifyIconW/DestroyWindow so re-entrant
            // window messages during teardown cannot observe a freeing State pointer.
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !icon.0.is_null() {
                let _ = Shell_NotifyIconW(NIM_DELETE, &state.data(""));
            }
            let _ = DestroyWindow(hwnd);
            if !icon.0.is_null() {
                let _ = DestroyIcon(icon);
            }
            drop(Box::from_raw(self.state));
        }
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const State;
    if !ptr.is_null() {
        let state = unsafe { &*ptr };
        if message == state.taskbar_created {
            let _ = state.events.send(TrayEvent::ShellRestart);
            return LRESULT(0);
        }
        if message == ACTIVATE_INSTANCE {
            let _ = state.events.send(TrayEvent::Open);
            return LRESULT(ACTIVATE_ACK);
        }
        if message == CALLBACK {
            match lparam.0 as u32 {
                NIN_BALLOONUSERCLICK => {
                    let event = match state.balloon_target.get() {
                        BalloonTarget::History => TrayEvent::History,
                        BalloonTarget::Live => TrayEvent::Live,
                    };
                    let _ = state.events.send(event);
                    let _ = state.events.send(TrayEvent::NoticeClosed);
                }
                NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT => {
                    let _ = state.events.send(TrayEvent::NoticeClosed);
                }
                WM_LBUTTONUP => {
                    let _ = state.events.send(TrayEvent::Open);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => unsafe {
                    popup(state);
                },
                _ => {}
            }
            return LRESULT(0);
        }
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

unsafe fn popup(state: &State) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("Stream Archive 열기"));
        let watcher_label = if state.watcher_running.get() {
            w!("LIVE 감시 중지")
        } else {
            w!("LIVE 감시 시작")
        };
        let _ = AppendMenuW(menu, MF_STRING, TOGGLE_WATCHER, watcher_label);
        let label = HSTRING::from(state.status.borrow().as_str());
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 3, &label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, EXIT, w!("종료"));
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_ok() {
            let _ = SetForegroundWindow(state.hwnd);
            let command = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                state.hwnd,
                None,
            )
            .0 as usize;
            let _ = PostMessageW(Some(state.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            match command {
                OPEN => {
                    let _ = state.events.send(TrayEvent::Open);
                }
                TOGGLE_WATCHER => {
                    let _ = state.events.send(TrayEvent::ToggleWatcher);
                }
                EXIT => {
                    let _ = state.events.send(TrayEvent::Exit);
                }
                _ => {}
            }
        }
        let _ = DestroyMenu(menu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn activate_existing_instance_targets_matching_scoped_window_only() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let title = format!("Stream Archive tray [ipc-test-{nonce}]");
        let other = format!("Stream Archive tray [ipc-test-other-{nonce}]");

        assert!(!try_activate_existing_instance(&title));

        let host = TrayHost::new_internal(&title, false).expect("hidden IPC window");
        assert!(!try_activate_existing_instance(&other));
        assert!(try_activate_existing_instance(&title));

        let outcome = host.poll(true);
        assert_eq!(outcome.events, vec![TrayEvent::Open]);
        assert!(!outcome.force_restore);

        drop(host);
        assert!(!try_activate_existing_instance(&title));
    }
}
