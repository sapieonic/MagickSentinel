//! Processes and what they cost, read in one call for the whole machine.

use anyhow::{bail, Context, Result};
use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
use windows::core::{Owned, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HANDLE, STATUS_INFO_LENGTH_MISMATCH};
use windows::Win32::Security::{
    GetSidSubAuthority, GetTokenInformation, TokenElevation, TokenIntegrityLevel, TOKEN_ELEVATION,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
use windows::Win32::System::Threading::{
    CreateProcessWithLogonW, OpenProcess, OpenProcessToken, LOGON_WITH_PROFILE,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};

#[derive(Debug, Clone, serde::Serialize)]
pub struct Proc {
    pub pid: u32,
    pub parent: u32,
    pub session: u32,
    pub name: String,
    /// What Task Manager calls "Memory": resident pages nobody else shares.
    pub private_ws: u64,
    pub ws: u64,
    pub private_bytes: u64,
    /// User plus kernel time.
    pub cpu_ms: u64,
    pub handles: u32,
    pub threads: u32,
}

/// Every process on the machine.
///
/// `SYSTEM_PROCESS_INFORMATION` is the only source of the private working set that needs
/// neither a handle to the process nor a performance counter. Its x64 layout is fixed;
/// the offsets are from winternl.h and the documented Windows internals headers.
pub fn all() -> Result<Vec<Proc>> {
    let mut buf: Vec<u64> = vec![0; 64 * 1024];
    loop {
        let mut need = 0u32;
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buf.as_mut_ptr() as *mut _,
                (buf.len() * 8) as u32,
                &mut need,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            let grown = (need as usize / 8 + 8 * 1024).max(buf.len() * 2);
            buf.resize(grown, 0);
            continue;
        }
        if status.is_err() {
            bail!("NtQuerySystemInformation: {status:?}");
        }
        break;
    }

    let mut out = Vec::new();
    let mut at = buf.as_ptr() as *const u8;
    loop {
        unsafe {
            let u32_at = |o: usize| at.add(o).cast::<u32>().read_unaligned();
            let u64_at = |o: usize| at.add(o).cast::<u64>().read_unaligned();
            let name_len = at.add(56).cast::<u16>().read_unaligned() as usize / 2;
            let name_ptr = u64_at(64) as *const u16;
            let name = if name_ptr.is_null() || name_len == 0 {
                String::new()
            } else {
                String::from_utf16_lossy(std::slice::from_raw_parts(name_ptr, name_len))
            };
            out.push(Proc {
                pid: u64_at(80) as u32,
                parent: u64_at(88) as u32,
                session: u32_at(100),
                name,
                private_ws: u64_at(8),
                ws: u64_at(144),
                private_bytes: u64_at(200),
                cpu_ms: (u64_at(40) + u64_at(48)) / 10_000,
                handles: u32_at(96),
                threads: u32_at(4),
            });
            let next = u32_at(0) as usize;
            if next == 0 {
                return Ok(out);
            }
            at = at.add(next);
        }
    }
}

/// Whether a process runs as an administrator, in words.
pub fn token(pid: u32) -> Result<String> {
    unsafe {
        let process = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut token = HANDLE::default();
        OpenProcessToken(*process, TOKEN_QUERY, &mut token)?;
        let token = Owned::new(token);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut n = 0;
        GetTokenInformation(
            *token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        )?;
        // The label is followed by the SID it points to.
        let mut label = [0u64; 16];
        GetTokenInformation(
            *token,
            TokenIntegrityLevel,
            Some(label.as_mut_ptr() as *mut _),
            std::mem::size_of_val(&label) as u32,
            &mut n,
        )?;
        let sid = (*(label.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
        let level = match *GetSidSubAuthority(sid, 0) {
            0x2000 => "medium",
            0x3000 => "high",
            0x4000 => "system",
            _ => "other",
        };
        let elevated = if elevation.TokenIsElevated != 0 { "elevated" } else { "not elevated" };
        Ok(format!("{elevated}, {level} integrity"))
    }
}

/// Try to serve a pipe that somebody else already serves.
pub fn add_pipe_instance(name: &str) -> Result<()> {
    unsafe {
        let handle = CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE,
            8,
            4096,
            4096,
            0,
            None,
        );
        if handle.is_invalid() {
            return Err(windows::core::Error::from_win32()).context("refused");
        }
        drop(Owned::new(handle));
        Ok(())
    }
}

/// Start a program on this desktop as another local user, with that user's own profile and
/// environment, as if they had logged on. Returns its process id.
pub fn start_as(user: &str, password: &str, command: &str) -> Result<u32> {
    let mut line: Vec<u16> = command.encode_utf16().chain([0]).collect();
    let start =
        STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut started = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessWithLogonW(
            &HSTRING::from(user),
            &HSTRING::from("."),
            &HSTRING::from(password),
            LOGON_WITH_PROFILE,
            PCWSTR::null(),
            PWSTR(line.as_mut_ptr()),
            PROCESS_CREATION_FLAGS(0),
            None,
            &HSTRING::from("C:\\"),
            &start,
            &mut started,
        )
        .with_context(|| format!("starting {command} as {user}"))?;
        drop((Owned::new(started.hThread), Owned::new(started.hProcess)));
    }
    Ok(started.dwProcessId)
}
