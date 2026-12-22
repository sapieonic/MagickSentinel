//! Capture tier, decided without linking the audio crate.
//!
//! `sentinel-capture/src/tier.rs` is the authority for this matrix. It is repeated here
//! because a SYSTEM service must not link WASAPI code (`tests/manifest.rs`); the two
//! have to be changed together.

/// `Some("A")`, `Some("B")`, or `None` for a machine that cannot capture calls.
///
/// `installation_type` is the registry value of that name: `Client`, `Server`,
/// `Server Core`. `arch` is the native `PROCESSOR_ARCHITECTURE`.
pub fn classify(build: u32, installation_type: &str, arch: &str) -> Option<&'static str> {
    if !arch.eq_ignore_ascii_case("AMD64") {
        return None;
    }
    // Server 2022 is 20348; no Windows 10 client build ever reaches it, and it must not
    // be used as a client threshold.
    if installation_type.starts_with("Server") {
        return (build >= 20348).then_some("A");
    }
    match build {
        22000.. => Some("A"),
        18362.. => Some("B"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn it_agrees_with_the_capture_crates_matrix() {
        for (build, kind, arch, tier) in [
            (26100, "Client", "AMD64", Some("A")),
            (22000, "Client", "AMD64", Some("A")),
            (20348, "Client", "AMD64", Some("B")),
            (19045, "Client", "AMD64", Some("B")),
            (18362, "Client", "AMD64", Some("B")),
            (17763, "Client", "AMD64", None),
            (9600, "Client", "AMD64", None),
            (26100, "Server", "AMD64", Some("A")),
            (20348, "Server", "AMD64", Some("A")),
            (20348, "Server Core", "AMD64", Some("A")),
            (19042, "Server Core", "AMD64", None),
            (17763, "Server", "AMD64", None),
            (26100, "Client", "ARM64", None),
            (19045, "Client", "x86", None),
            (0, "", "AMD64", None),
        ] {
            assert_eq!(classify(build, kind, arch), tier, "{build} {kind} {arch}");
        }
    }
}
