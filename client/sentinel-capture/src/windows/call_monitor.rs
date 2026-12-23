//! The call monitor over WASAPI session enumeration.
//!
//! Gathers facts and nothing more; what they mean is decided in [`crate::callwatch`].
//!
//! It is polled a few times a second for a whole shift, so an idle poll is only "are
//! there active sessions on the capture endpoints". Render endpoints and the process
//! table are looked at once something holds a microphone, and a process is looked up
//! once.
//!
//! **New sessions.** Microsoft documents that a session enumerator "might not be aware of
//! the new sessions" created after its manager. So the enumerator is requested afresh on
//! every poll, and the manager itself is replaced when it announces a new session, or
//! after [`MANAGER_MAX_AGE`] in case an announcement was lost. If announcements cannot be
//! registered at all, it is replaced every time.

use super::endpoint_loopback::endpoint_id;
use super::notification::DeviceNotifications;
use super::{audio_error, device_enumerator};
use crate::call::{CallMonitor, CallSignal};
use crate::callwatch::{ActiveSession, CallWatch, Process, ProcessTable, Renders};
use crate::device::{DeviceEvent, DeviceId};
use crate::source::Result;
use sentinel_core::config::SoftphoneConfig;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{implement, Interface};
use windows::Win32::Foundation::{CloseHandle, FILETIME, S_OK};
use windows::Win32::Media::Audio::{
    eCapture, eRender, AudioSessionStateActive, EDataFlow, IAudioSessionControl,
    IAudioSessionControl2, IAudioSessionManager2, IAudioSessionNotification,
    IAudioSessionNotification_Impl, IMMDevice, IMMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

const MANAGER_MAX_AGE: Duration = Duration::from_secs(10);
/// Device notifications drive this; the timer only covers one that never came.
const ENDPOINTS_MAX_AGE: Duration = Duration::from_secs(60);

pub struct WasapiCallMonitor {
    watch: CallWatch,
    /// Absent until first needed, and dropped after an error so that the next poll starts
    /// clean once the audio service is back.
    devices: Option<Devices>,
    mics: Vec<ActiveSession>,
}

struct Devices {
    enumerator: IMMDeviceEnumerator,
    changes: Receiver<DeviceEvent>,
    _notifications: DeviceNotifications,
    listed_at: Option<Instant>,
    capture: Vec<Endpoint>,
    render: Vec<Endpoint>,
}

impl WasapiCallMonitor {
    pub fn new(cfg: &SoftphoneConfig) -> Result<Self> {
        Ok(WasapiCallMonitor {
            watch: CallWatch::new(cfg, std::process::id()),
            devices: Some(Devices::new()?),
            mics: Vec::new(),
        })
    }

    pub fn set_config(&mut self, cfg: &SoftphoneConfig) {
        self.watch.set_config(cfg);
    }
}

impl CallMonitor for WasapiCallMonitor {
    /// An error means the audio service could not be asked, not that a call ended.
    fn poll(&mut self) -> Result<CallSignal> {
        let mut devices = match self.devices.take() {
            Some(d) => d,
            None => Devices::new()?,
        };
        devices.refresh()?;
        self.mics.clear();
        devices.active_on(eCapture, &mut self.mics, &mut Vec::new())?;
        let signal = self.watch.poll(&self.mics, &mut Snapshot::default(), || {
            let mut playing = Renders::default();
            let Renders { sessions, unread } = &mut playing;
            if let Err(e) = devices.active_on(eRender, sessions, unread) {
                tracing::debug!(error = %e, "render sessions could not be read");
            }
            playing
        });
        self.devices = Some(devices);
        Ok(signal)
    }
}

impl Devices {
    fn new() -> Result<Self> {
        let (tx, changes) = channel();
        Ok(Devices {
            enumerator: device_enumerator()?,
            changes,
            _notifications: DeviceNotifications::register(tx)?,
            listed_at: None,
            capture: Vec::new(),
            render: Vec::new(),
        })
    }

    fn refresh(&mut self) -> Result<()> {
        let changed = self.changes.try_iter().count() > 0;
        if !changed && self.listed_at.is_some_and(|t| t.elapsed() < ENDPOINTS_MAX_AGE) {
            return Ok(());
        }
        for (flow, known) in [(eCapture, &mut self.capture), (eRender, &mut self.render)] {
            let found = unsafe { self.enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }
                .map_err(|e| audio_error("EnumAudioEndpoints", &e))?;
            let count =
                unsafe { found.GetCount() }.map_err(|e| audio_error("endpoint count", &e))?;
            // Nothing is carried over: an endpoint that was unplugged and came back has the
            // same id, but the old session manager for it stays silently empty.
            known.clear();
            for i in 0..count {
                let Ok(device) = (unsafe { found.Item(i) }) else { continue };
                let Ok(id) = endpoint_id(&device) else { continue };
                known.push(Endpoint { id, device, sessions: None });
            }
        }
        self.listed_at = Some(Instant::now());
        Ok(())
    }

    /// Append the active sessions on every endpoint of one direction. Endpoints that fail
    /// are listed in `unread`; it is an error only if none could be read.
    fn active_on(
        &mut self,
        flow: EDataFlow,
        out: &mut Vec<ActiveSession>,
        unread: &mut Vec<DeviceId>,
    ) -> Result<()> {
        let endpoints = if flow == eCapture { &mut self.capture } else { &mut self.render };
        let mut readable = endpoints.is_empty();
        let mut failure = None;
        for endpoint in endpoints {
            match endpoint.active_sessions(out) {
                Ok(()) => readable = true,
                Err(e) => {
                    tracing::debug!(error = %e, "audio endpoint skipped");
                    self.listed_at = None;
                    unread.push(endpoint.id.clone());
                    failure = Some(audio_error("audio sessions", &e));
                }
            }
        }
        match failure {
            Some(e) if !readable => Err(e),
            _ => Ok(()),
        }
    }
}

struct Endpoint {
    id: DeviceId,
    device: IMMDevice,
    sessions: Option<Sessions>,
}

impl Endpoint {
    fn active_sessions(&mut self, out: &mut Vec<ActiveSession>) -> windows::core::Result<()> {
        if self.sessions.as_ref().is_some_and(Sessions::is_stale) {
            self.sessions = None;
        }
        let sessions = match &mut self.sessions {
            Some(s) => s,
            none => none.insert(Sessions::open(&self.device)?),
        };
        let list = unsafe { sessions.manager.GetSessionEnumerator() }?;
        for i in 0..unsafe { list.GetCount() }? {
            // A session can end between the count and here.
            let Ok(control) = (unsafe { list.GetSession(i) }) else { continue };
            if unsafe { control.GetState() } != Ok(AudioSessionStateActive) {
                continue;
            }
            let Ok(control) = control.cast::<IAudioSessionControl2>() else { continue };
            // S_OK is "yes", S_FALSE "no".
            if unsafe { control.IsSystemSoundsSession() } == S_OK {
                continue;
            }
            match unsafe { control.GetProcessId() } {
                Ok(pid) if pid != 0 => {
                    out.push(ActiveSession { pid, endpoint: self.id.clone() })
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// A session manager and the subscription that says when it is out of date.
struct Sessions {
    manager: IAudioSessionManager2,
    sink: Option<IAudioSessionNotification>,
    outdated: Arc<AtomicBool>,
    opened: Instant,
}

impl Sessions {
    fn open(device: &IMMDevice) -> windows::core::Result<Self> {
        let manager: IAudioSessionManager2 = unsafe { device.Activate(CLSCTX_ALL, None) }?;
        let outdated = Arc::new(AtomicBool::new(false));
        let sink: IAudioSessionNotification = NewSession { outdated: outdated.clone() }.into();
        let registered = unsafe { manager.RegisterSessionNotification(&sink) };
        Ok(Sessions {
            manager,
            sink: registered.is_ok().then_some(sink),
            outdated,
            opened: Instant::now(),
        })
    }

    fn is_stale(&self) -> bool {
        self.sink.is_none()
            || self.outdated.load(Ordering::Relaxed)
            || self.opened.elapsed() > MANAGER_MAX_AGE
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        if let Some(sink) = &self.sink {
            let _ = unsafe { self.manager.UnregisterSessionNotification(sink) };
        }
    }
}

/// Only sets a flag: the audio engine holds a lock while it calls, and calling back into
/// it from here deadlocks.
#[implement(IAudioSessionNotification)]
struct NewSession {
    outdated: Arc<AtomicBool>,
}

#[allow(non_snake_case)]
impl IAudioSessionNotification_Impl for NewSession_Impl {
    fn OnSessionCreated(
        &self,
        _session: Option<&IAudioSessionControl>,
    ) -> windows::core::Result<()> {
        self.outdated.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// The process table at one moment, taken only if something is looked up.
#[derive(Default)]
struct Snapshot {
    /// PID to parent and name.
    processes: Option<HashMap<u32, (u32, String)>>,
}

impl ProcessTable for Snapshot {
    fn process(&mut self, pid: u32) -> Option<Process> {
        let processes = self.processes.get_or_insert_with(snapshot);
        let (parent, name) = processes.get(&pid)?.clone();
        Some(Process {
            pid,
            parent,
            started: started_at(pid),
            name,
            other_session: match (session_of(pid), session_of(std::process::id())) {
                (Some(theirs), Some(ours)) => theirs != ours,
                _ => false,
            },
        })
    }
}

fn snapshot() -> HashMap<u32, (u32, String)> {
    let mut out = HashMap::new();
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "process snapshot failed");
            return out;
        }
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while more {
        let name = &entry.szExeFile;
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let name = String::from_utf16_lossy(&name[..len]);
        out.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
        more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    out
}

/// Creation time as a `FILETIME`, or zero where Windows will not say.
fn started_at(pid: u32) -> u64 {
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return 0;
    };
    let (mut created, mut other) = (FILETIME::default(), [FILETIME::default(); 3]);
    let [exit, kernel, user] = &mut other;
    let read = unsafe { GetProcessTimes(process, &mut created, exit, kernel, user) };
    let _ = unsafe { CloseHandle(process) };
    match read {
        Ok(()) => (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64,
        Err(_) => 0,
    }
}

fn session_of(pid: u32) -> Option<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(pid, &mut session) }.ok().map(|()| session)
}
