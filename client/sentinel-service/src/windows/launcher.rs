//! Starting, finding and stopping `SentinelAgent.exe` in an interactive session.
//!
//! This is the reason the client is two processes. The service runs in session 0, where
//! there is no audio endpoint and no desktop, so the agent has to run in the user's.
//! `CreateProcessAsUserW` with a token from `WTSQueryUserToken` is the supported way
//! across — and not a `Run` key, which the user can delete.
//!
//! Easy to get wrong, each failing in a way that does not point at itself:
//!
//! * **`lpDesktop` must be `winsta0\default`**, or the agent runs normally on session 0's
//!   invisible window station and no window ever appears.
//! * **The environment must come from `CreateEnvironmentBlock`**, or the agent gets
//!   SYSTEM's `%LOCALAPPDATA%`; and **`CREATE_UNICODE_ENVIRONMENT`** must say it is
//!   UTF-16, or it is read as empty.
//! * **`WTSQueryUserToken` needs `SE_TCB_NAME`**, which LocalSystem has and an
//!   administrator does not, so none of this works from an elevated prompt.

use crate::ipc::stop_event_name;
use windows::core::{Owned, HSTRING, PWSTR};
use windows::Win32::Foundation::{
    ERROR_CTX_WINSTATION_NOT_FOUND, ERROR_NO_TOKEN, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSActive, WTSDisconnected, WTSEnumerateSessionsW, WTSFreeMemory,
    WTSQueryUserToken, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, OpenProcess, QueryFullProcessImageNameW, ResetEvent,
    SetEvent, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
    PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, STARTUPINFOW,
};

/// Full control for SYSTEM; the user's agent may wait on it and nothing else, so one user
/// cannot stop another's.
const STOP_EVENT_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x100000;;;BU)";

/// A running agent.
pub struct AgentProcess {
    process: Owned<HANDLE>,
    /// `None` when the event could not be made. The agent is then terminated instead of
    /// asked.
    stop: Option<Owned<HANDLE>>,
    pub pid: u32,
}

impl AgentProcess {
    /// For [`super::scm::Events::wait`].
    pub fn handle(&self) -> HANDLE {
        *self.process
    }

    /// Asked through the handle and not `GetExitCodeProcess`, whose "still running" is a
    /// value a process can also exit with.
    pub fn has_exited(&self) -> bool {
        self.wait(0)
    }

    pub fn wait(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(*self.process, timeout_ms) == WAIT_OBJECT_0 }
    }

    /// Ask the agent to close the call it is recording and exit.
    pub fn request_stop(&self) {
        if let Some(event) = &self.stop {
            unsafe {
                let _ = SetEvent(**event);
            }
        }
    }

    pub fn can_be_asked(&self) -> bool {
        self.stop.is_some()
    }

    pub fn terminate(&self) {
        unsafe {
            let _ = TerminateProcess(*self.process, 1);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// The session is at the logon screen, or gone.
    #[error("nobody is signed in to this session")]
    NoUser,
    #[error(transparent)]
    Windows(#[from] windows::core::Error),
}

/// Sessions that may have a user in them, whether or not they are on screen.
///
/// Asked at start-up because `WTS_SESSION_LOGON` is only sent for logons that happen
/// while the service is running: not for the administrator who is installing it, nor for
/// a user who beat a slow boot to the desktop.
pub fn existing_sessions() -> Vec<u32> {
    let mut info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        if let Err(e) = WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info, &mut count)
        {
            tracing::error!(error = %e, "could not list the sessions on this machine");
            return Vec::new();
        }
        let sessions = std::slice::from_raw_parts(info, count as usize)
            .iter()
            .filter(|s| s.SessionId != 0 && (s.State == WTSActive || s.State == WTSDisconnected))
            .map(|s| s.SessionId)
            .collect();
        WTSFreeMemory(info as *mut _);
        sessions
    }
}

/// The agent in `session_id`: one left running by a service that crashed, or a new one.
///
/// Starting a second would only make it notice the first and exit, which looks exactly
/// like a crash and would be retried for ever.
pub fn adopt_or_launch(session_id: u32, exe: &str) -> Result<AgentProcess, LaunchError> {
    if let Some((process, pid)) = find_running(session_id, exe) {
        tracing::info!(session = session_id, pid, "found an agent already running");
        return Ok(AgentProcess { process, stop: stop_event(session_id), pid });
    }
    launch(session_id, exe)
}

fn launch(session_id: u32, exe: &str) -> Result<AgentProcess, LaunchError> {
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(session_id, &mut token).map_err(|e| {
            let gone = [ERROR_NO_TOKEN, ERROR_CTX_WINSTATION_NOT_FOUND];
            if gone.iter().any(|g| e.code() == g.to_hresult()) {
                LaunchError::NoUser
            } else {
                LaunchError::Windows(e)
            }
        })?;
        let token = Owned::new(token);
        let stop = stop_event(session_id);

        let mut env = std::ptr::null_mut();
        // `false`: do not merge in the service's own environment.
        CreateEnvironmentBlock(&mut env, *token, false)?;

        // CreateProcessAsUserW may write to the command line, so it cannot be a literal.
        let mut cmdline: Vec<u16> = format!("\"{exe}\"\0").encode_utf16().collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let created = CreateProcessAsUserW(
            *token,
            None,
            PWSTR(cmdline.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            Some(env),
            None,
            &si,
            &mut pi,
        );
        let _ = DestroyEnvironmentBlock(env);
        created?;
        drop(Owned::new(pi.hThread));
        Ok(AgentProcess { process: Owned::new(pi.hProcess), stop, pid: pi.dwProcessId })
    }
}

/// The session's stop event, unset.
fn stop_event(session_id: u32) -> Option<Owned<HANDLE>> {
    let name = HSTRING::from(stop_event_name(session_id));
    let sddl = HSTRING::from(STOP_EVENT_SDDL);
    let event = unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)
            .and_then(|()| {
                let attributes = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                };
                let event = CreateEventW(Some(&attributes), true, false, &name);
                let _ = LocalFree(HLOCAL(sd.0));
                event
            })
            // An earlier agent still holding it keeps it alive, and set.
            .and_then(|event| {
                let event = Owned::new(event);
                ResetEvent(*event).map(|()| event)
            })
    };
    event
        .map_err(|e| {
            tracing::warn!(session = session_id, error = %e, "no stop event for this session")
        })
        .ok()
}

/// A process running `exe` itself — not merely something with the same name — in this
/// session.
fn find_running(session_id: u32, exe: &str) -> Option<(Owned<HANDLE>, u32)> {
    let file_name = std::path::Path::new(exe).file_name()?.to_str()?.to_owned();
    unsafe {
        let snapshot = Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(*snapshot, &mut entry);
        while more.is_ok() {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            let pid = entry.th32ProcessID;
            let mut session = 0;
            if name.eq_ignore_ascii_case(&file_name)
                && ProcessIdToSessionId(pid, &mut session).is_ok()
                && session == session_id
            {
                if let Some(process) = open_if_image_is(pid, exe) {
                    return Some((process, pid));
                }
            }
            more = Process32NextW(*snapshot, &mut entry);
        }
    }
    None
}

unsafe fn open_if_image_is(pid: u32, exe: &str) -> Option<Owned<HANDLE>> {
    let access = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
    let process = Owned::new(OpenProcess(access, false, pid).ok()?);
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    QueryFullProcessImageNameW(*process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len)
        .ok()?;
    String::from_utf16_lossy(&path[..len as usize]).eq_ignore_ascii_case(exe).then_some(process)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_agent_is_found_by_its_full_path_in_its_own_session() {
        let me = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        let mut session = 0;
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session).unwrap() };
        let (process, pid) = find_running(session, &me).expect("this test process is running");
        assert_eq!(pid, std::process::id());
        let found = AgentProcess { process, stop: None, pid };
        assert!(!found.has_exited());

        assert!(find_running(session + 1, &me).is_none(), "another session's agent is not ours");
        let name = std::path::Path::new(&me).file_name().unwrap().to_str().unwrap().to_owned();
        assert!(find_running(session, &format!(r"C:\elsewhere\{name}")).is_none());
    }

    #[test]
    fn a_leftover_stop_request_does_not_stop_the_next_agent() {
        // Any session number no real session has.
        let earlier = stop_event(4_000_000_001).unwrap();
        unsafe { SetEvent(*earlier).unwrap() };
        let next = stop_event(4_000_000_001).unwrap();
        assert_ne!(unsafe { WaitForSingleObject(*next, 0) }, WAIT_OBJECT_0);
    }
}
