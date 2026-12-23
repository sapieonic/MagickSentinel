//! The machine's data directory: created, and its permissions set, on every start.
//!
//! The service does this rather than the MSI for two reasons. `%PROGRAMDATA%` lets any
//! user create folders, so whatever is already there cannot be trusted. And the MSI's
//! `util:PermissionEx` only *adds* entries to the inherited ACL, so leaving `Users` off
//! a folder left them with the access they inherited; `staging\`, from which SYSTEM runs
//! installers, was writable by everyone.
//!
//! | Path | Users may |
//! |---|---|
//! | root | read, and create files that every user can then modify: the spool, which outlives a shift change |
//! | `device\` | read: certificate, wrapped spool key |
//! | `logs\` | read, and create files of their own |
//! | `dumps\` | create files, and read only their own: a dump holds heap |
//! | `staging\` | nothing |
//!
//! Users cannot delete or rename the folders. Someone who could would swap one for a
//! junction and have SYSTEM write wherever it pointed.

use std::io;
use std::path::Path;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, ACL, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};

/// Full control for SYSTEM and Administrators, on this and everything below.
macro_rules! machine_owned {
    ($users:literal) => {
        concat!("O:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", $users)
    };
}

// 0x1200a9 read and execute, 0x1200ab the same plus "create file here", 0x1301bf modify.
const ROOT: &str = machine_owned!("(A;;0x1200ab;;;BU)(A;OINPIO;0x1301bf;;;BU)");
const DEVICE: &str = machine_owned!("(A;OICI;0x1200a9;;;BU)");
const LOGS: &str = machine_owned!("(A;OICI;0x1200a9;;;BU)(A;;0x2;;;BU)(A;OINPIO;0x1301bf;;;CO)");
const DUMPS: &str = machine_owned!("(A;;0x1200ab;;;BU)(A;OINPIO;0x1301bf;;;CO)");
const STAGING: &str = machine_owned!("");

pub const LOGS_DIR: &str = "logs";
pub const DUMPS_DIR: &str = "dumps";

/// Create the tree under `root` and lock it down. The root first: it is what stops the
/// others from being replaced while this runs.
pub fn prepare(root: &Path) -> io::Result<()> {
    // A user who made this folder before we were installed owns it, and could rename
    // everything below it.
    if let Some(company) = root.parent().filter(|p| p.ends_with("MagickVoice")) {
        secure(company, DEVICE)?;
    }
    for (dir, sddl) in [
        (root.to_path_buf(), ROOT),
        (root.join("device"), DEVICE),
        (root.join(LOGS_DIR), LOGS),
        (root.join(DUMPS_DIR), DUMPS),
        (root.join("staging"), STAGING),
    ] {
        secure(&dir, sddl)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
    }
    Ok(())
}

fn secure(dir: &Path, sddl: &str) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
        return Err(io::Error::other("this is a link to somewhere else; remove it"));
    }
    let sddl = HSTRING::from(sddl);
    let path = HSTRING::from(dir.as_os_str());
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let (mut dacl, mut owner) = (std::ptr::null_mut::<ACL>(), PSID::default());
        let (mut present, mut defaulted) = (BOOL(0), BOOL(0));
        let parsed = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)
            .and_then(|()| GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted));
        let dacl_info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let set = |info, owner| {
            SetNamedSecurityInfoW(&path, SE_FILE_OBJECT, info, owner, PSID::default(), Some(dacl), None)
                .ok()
        };
        // The owner matters as much as the DACL, because an owner can always rewrite it.
        // Only SYSTEM may give a folder to SYSTEM, though, and `--console` is not SYSTEM.
        let result = parsed.and_then(|()| {
            set(dacl_info | OWNER_SECURITY_INFORMATION, owner)
                .or_else(|_| set(dacl_info, PSID::default()))
        });
        let _ = LocalFree(HLOCAL(sd.0));
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_can_be_prepared_twice_around_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Sentinel");
        prepare(&root).unwrap();
        std::fs::write(root.join("spool.db"), b"audio").unwrap();
        std::fs::write(root.join("device").join("device.crt"), b"cert").unwrap();
        prepare(&root).unwrap();
        assert_eq!(std::fs::read(root.join("spool.db")).unwrap(), b"audio");
        assert_eq!(std::fs::read(root.join("device").join("device.crt")).unwrap(), b"cert");
    }

    #[test]
    fn only_the_spool_is_writable_by_every_user() {
        // MODIFY for every user appears on files in the root, and nowhere else.
        for sddl in [DEVICE, LOGS, DUMPS, STAGING] {
            assert!(!sddl.contains("0x1301bf;;;BU"), "{sddl}");
        }
        assert!(!STAGING.contains("BU") && !STAGING.contains("CO"));
        for sddl in [ROOT, DEVICE, LOGS, DUMPS, STAGING] {
            assert!(sddl.contains("D:P("), "inherited entries must not survive: {sddl}");
        }
    }
}
