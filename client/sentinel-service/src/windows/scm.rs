//! Service Control Manager plumbing.
//!
//! The SCM calls [`handler`] on threads of its own. It turns each control into a
//! [`ServiceEvent`], and the service body blocks in [`Events::wait`] until there is one,
//! an agent process exits, or a deadline passes. Nothing polls.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::core::PWSTR;
use windows::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, HANDLE, NO_ERROR};
use windows::Win32::System::RemoteDesktop::WTSSESSION_NOTIFICATION;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
    WTS_SESSION_UNLOCK,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceEvent {
    /// Somebody may be signed in to this session and in front of it. Raised for logon and
    /// also for unlock and reconnect, so an agent missed once is not missed all day.
    SessionActive(u32),
    SessionLogoff(u32),
    /// The credential worker finished.
    CredentialChecked { newly_enrolled: bool, next_check: Duration },
    Stop,
}

/// A queue the body can wait on together with process handles.
pub struct Events {
    signal: HANDLE,
    queue: Mutex<VecDeque<ServiceEvent>>,
}

// An event handle is process-wide and usable from any thread.
unsafe impl Send for Events {}
unsafe impl Sync for Events {}

impl Events {
    pub fn new() -> windows::core::Result<Self> {
        let signal = unsafe { CreateEventW(None, false, false, None)? };
        Ok(Events { signal, queue: Mutex::default() })
    }

    pub fn post(&self, event: ServiceEvent) {
        self.queue.lock().unwrap().push_back(event);
        unsafe {
            let _ = SetEvent(self.signal);
        }
    }

    /// Block until an event arrives, one of `processes` exits, or `timeout` passes, then
    /// take every queued event.
    pub fn wait(&self, processes: &[HANDLE], timeout: Option<Duration>) -> Vec<ServiceEvent> {
        let mut handles = vec![self.signal];
        // The kernel's limit is 64. No desktop has that many sessions, and the ones left
        // out are still noticed at the next wake.
        handles.extend(processes.iter().take(63));
        let ms = timeout.map_or(INFINITE, |t| {
            // Rounded up: waking a millisecond early would find nothing due and spin.
            u32::try_from(t.as_millis() + 1).unwrap_or(INFINITE - 1)
        });
        unsafe { WaitForMultipleObjects(&handles, false, ms) };
        self.queue.lock().unwrap().drain(..).collect()
    }
}

static EVENTS: OnceLock<Events> = OnceLock::new();
static BODY: OnceLock<fn(&'static Events)> = OnceLock::new();
/// The `SERVICE_STATUS_HANDLE`, zero until registered.
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
static CHECKPOINT: AtomicU32 = AtomicU32::new(1);

/// What the SCM is told to wait for a pending state to advance. The body reports
/// progress far more often than this while it waits for agents to finish.
const WAIT_HINT_MS: u32 = 20_000;

fn set_status(state: SERVICE_STATUS_CURRENT_STATE, accept: u32) {
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accept,
        dwWin32ExitCode: NO_ERROR.0,
        dwServiceSpecificExitCode: 0,
        // Only read in a pending state; a stale value elsewhere makes some management
        // tools show the service as still starting.
        dwCheckPoint: if pending { CHECKPOINT.fetch_add(1, Ordering::SeqCst) } else { 0 },
        dwWaitHint: if pending { WAIT_HINT_MS } else { 0 },
    };
    let handle = SERVICE_STATUS_HANDLE(STATUS_HANDLE.load(Ordering::SeqCst) as *mut _);
    if !handle.is_invalid() {
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }
}

/// Tell the SCM the stop is still progressing.
pub fn report_stopping() {
    set_status(SERVICE_STOP_PENDING, 0);
}

fn post(event: ServiceEvent) {
    if let Some(events) = EVENTS.get() {
        events.post(event);
    }
}

/// The SCM's control callback. It must return promptly, so it only posts.
unsafe extern "system" fn handler(
    control: u32,
    event_type: u32,
    event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report_stopping();
            post(ServiceEvent::Stop);
        }
        SERVICE_CONTROL_SESSIONCHANGE if !event_data.is_null() => {
            let session = (*(event_data as *const WTSSESSION_NOTIFICATION)).dwSessionId;
            match event_type {
                WTS_SESSION_LOGON | WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT
                | WTS_REMOTE_CONNECT => post(ServiceEvent::SessionActive(session)),
                WTS_SESSION_LOGOFF => post(ServiceEvent::SessionLogoff(session)),
                _ => {}
            }
        }
        SERVICE_CONTROL_SESSIONCHANGE | SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED.0,
    }
    NO_ERROR.0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = windows::core::HSTRING::from(crate::recovery::SERVICE_NAME);
    // The Ex form: the older one has no parameter through which a session id could
    // arrive.
    let Ok(status_handle) = RegisterServiceCtrlHandlerExW(&name, Some(handler), None) else {
        return;
    };
    STATUS_HANDLE.store(status_handle.0 as isize, Ordering::SeqCst);

    // SESSIONCHANGE has to be accepted here or the SCM never delivers it.
    set_status(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
    );
    if let (Some(body), Some(events)) = (BODY.get(), EVENTS.get()) {
        body(events);
    }
    set_status(SERVICE_STOPPED, 0);
}

/// Hand control to the SCM. Returns when the service has stopped.
///
/// `body` runs on the SCM's `ServiceMain` thread and must return when it sees
/// [`ServiceEvent::Stop`].
pub fn run(body: fn(&'static Events)) -> windows::core::Result<()> {
    let _ = BODY.set(body);
    let _ = EVENTS.set(Events::new()?);
    let mut name: Vec<u16> =
        crate::recovery::SERVICE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_posted_event_ends_the_wait_and_none_is_lost() {
        let events = Events::new().unwrap();
        events.post(ServiceEvent::SessionActive(1));
        events.post(ServiceEvent::SessionLogoff(1));
        assert_eq!(
            events.wait(&[], None),
            [ServiceEvent::SessionActive(1), ServiceEvent::SessionLogoff(1)]
        );
        assert!(events.wait(&[], Some(Duration::from_millis(1))).is_empty());
    }

    #[test]
    fn a_process_exiting_ends_the_wait() {
        use std::os::windows::io::AsRawHandle;
        let events = Events::new().unwrap();
        let mut child = std::process::Command::new("cmd").args(["/c", "exit"]).spawn().unwrap();
        assert!(events.wait(&[HANDLE(child.as_raw_handle())], None).is_empty());
        child.wait().unwrap();
    }
}
