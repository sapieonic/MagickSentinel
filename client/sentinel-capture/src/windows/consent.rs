//! Reads what [`crate::consent`] decides on.

use crate::consent::Consent;
use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};

const POLICY: PCWSTR = w!(r"SOFTWARE\Policies\Microsoft\Windows\AppPrivacy");
const STORE: [PCWSTR; 2] = [
    w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone"),
    w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged"),
];

/// The user is the one this process runs as.
pub fn microphone() -> Consent {
    Consent {
        policy: policy(),
        machine: STORE.map(|key| value(HKEY_LOCAL_MACHINE, key)),
        user: STORE.map(|key| value(HKEY_CURRENT_USER, key)),
    }
}

fn policy() -> Option<u32> {
    let mut out = 0u32;
    let mut size = std::mem::size_of_val(&out) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            POLICY,
            w!("LetAppsAccessMicrophone"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut out).cast()),
            Some(&mut size),
        )
    }
    .is_ok()
    .then_some(out)
}

fn value(root: HKEY, key: PCWSTR) -> Option<String> {
    // The values are single words. One that does not fit is not one of them.
    let mut buf = [0u16; 16];
    let mut size = std::mem::size_of_val(&buf) as u32;
    unsafe {
        RegGetValueW(
            root,
            key,
            w!("Value"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .is_ok()
    .then(|| String::from_utf16_lossy(&buf).trim_end_matches('\0').to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_can_be_asked() {
        // What it says depends on the PC. That it says something readable does not.
        let consent = super::microphone();
        println!("{consent:?}, denied: {:?}", consent.denied());
        for value in consent.machine.iter().chain(&consent.user).flatten() {
            assert!(!value.is_empty() && value.is_ascii(), "{value:?}");
        }
    }
}
