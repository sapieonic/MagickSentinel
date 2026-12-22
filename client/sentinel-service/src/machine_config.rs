//! Where this machine's configuration comes from.
//!
//! The registry values the MSI wrote, read fresh on every request. They used to be
//! copied to `config.json` on first start and never looked at again, so re-running the
//! installer with a corrected gateway URL or OAuth client id changed nothing.
//!
//! `config.json` is now only the fallback for a binary that was not installed: a
//! developer's machine.
//!
//! Tenant *policy* is not here. `GET /v1/policy` needs a signed-in user's token as well
//! as the device certificate, and this process never has one; the agent fetches it.

use sentinel_core::config::LocalConfig;
use std::path::Path;

/// The machine configuration in force now.
///
/// `device_id` is filled in from the enrollment record, which is the only thing that
/// knows it.
pub fn load(data_dir: &Path) -> LocalConfig {
    let mut config = installed()
        .or_else(|| {
            std::fs::read_to_string(data_dir.join("config.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        })
        .unwrap_or_default();
    if config.device_id.is_none() {
        config.device_id = crate::device::load_identity(&data_dir.join("device"))
            .ok()
            .flatten()
            .map(|identity| identity.device_id);
    }
    config
}

fn installed() -> Option<LocalConfig> {
    #[cfg(windows)]
    {
        crate::windows::machine::local_config_from_registry()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{save_identity, DeviceIdentity};

    #[test]
    fn a_missing_or_corrupt_file_is_the_default_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).api_base_url, LocalConfig::default().api_base_url);
        std::fs::write(dir.path().join("config.json"), b"{ not json").unwrap();
        assert_eq!(load(dir.path()).api_base_url, LocalConfig::default().api_base_url);
    }

    #[test]
    fn the_device_id_comes_from_the_enrollment_record() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).device_id, None);
        save_identity(
            &dir.path().join("device"),
            &DeviceIdentity {
                device_id: "d-1".into(),
                machine_guid: String::new(),
                hw_fingerprint: String::new(),
                not_after: String::new(),
                cert_path: String::new(),
                ca_chain_path: String::new(),
            },
        )
        .unwrap();
        assert_eq!(load(dir.path()).device_id.as_deref(), Some("d-1"));
    }
}
