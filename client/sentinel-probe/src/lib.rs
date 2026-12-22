//! Diagnostic and test tools for call detection. **Not part of the product**: nothing
//! here is packaged in the MSI, and nothing here talks to a server.
//!
//! | Binary | For |
//! |---|---|
//! | `sentinel-probe` | a person: shows what call detection sees on this PC |
//! | `fake-call` | CI: a stand-in calling application, scripted by argv |
//! | `call-rig` | CI: sets up virtual audio, runs scenarios, judges the result |
//!
//! [`platform`] is the only module that names the live monitor and capture source.

pub mod analyze;
pub mod clock;
pub mod engine;
pub mod httpd;
pub mod platform;
pub mod scenario;
pub mod script;
pub mod uploaded;
pub mod voice;

#[cfg(windows)]
pub mod win;
