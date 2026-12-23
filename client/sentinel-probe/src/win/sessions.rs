//! Every audio session on every active endpoint, as Windows reports it.
//!
//! This is the raw evidence behind call detection, kept apart from the product's monitor
//! so the two can be compared when they disagree.

use super::proc::{self, Proc};
use anyhow::{Context, Result};
use sentinel_capture::device::{AudioDevice, Direction};
use sentinel_capture::windows::endpoint_loopback::enumerate_endpoints;
use windows::core::Interface;
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateInactive, IAudioSessionControl2,
    IAudioSessionManager2,
};
use windows::Win32::System::Com::CLSCTX_ALL;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Session {
    pub endpoint: String,
    #[serde(skip)]
    pub endpoint_id: String,
    pub direction: Direction,
    pub pid: u32,
    pub process: String,
    /// Topmost ancestor running the same executable.
    pub root_pid: u32,
    pub state: &'static str,
}

/// List the sessions.
pub fn list() -> Result<Vec<Session>> {
    let devices: Vec<AudioDevice> =
        enumerate_endpoints()?.into_iter().filter(|d| d.active).collect();
    let procs = proc::all()?;
    let mut out = Vec::new();
    for d in devices {
        let dev = super::endpoints::open_device(&d.id.0)?;
        let manager: IAudioSessionManager2 =
            unsafe { dev.Activate(CLSCTX_ALL, None) }.context("IAudioSessionManager2")?;
        let sessions = unsafe { manager.GetSessionEnumerator() }.context("GetSessionEnumerator")?;
        for i in 0..unsafe { sessions.GetCount() }? {
            let ctl: IAudioSessionControl2 = unsafe { sessions.GetSession(i) }?.cast()?;
            // The "system sounds" session has no single owner and is never a call.
            let pid = unsafe { ctl.GetProcessId() }.unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let state = match unsafe { ctl.GetState() }? {
                s if s == AudioSessionStateActive => "active",
                s if s == AudioSessionStateInactive => "inactive",
                _ => "expired",
            };
            let (process, root_pid) = root(&procs, pid);
            out.push(Session {
                endpoint: d.friendly_name.clone(),
                endpoint_id: d.id.0.clone(),
                direction: d.direction,
                pid,
                process,
                root_pid,
                state,
            });
        }
    }
    Ok(out)
}

fn root(procs: &[Proc], pid: u32) -> (String, u32) {
    let find = |pid| procs.iter().find(|p| p.pid == pid);
    let Some(mut p) = find(pid) else { return (String::new(), pid) };
    let name = p.name.clone();
    // Bounded, because a recycled parent pid can make a loop.
    for _ in 0..16 {
        match find(p.parent) {
            Some(up) if up.pid != p.pid && up.name.eq_ignore_ascii_case(&name) => p = up,
            _ => break,
        }
    }
    (name, p.pid)
}
