//! Processes and what they cost, read in one call for the whole machine.

use anyhow::{bail, Result};
use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
use windows::Win32::Foundation::STATUS_INFO_LENGTH_MISMATCH;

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
