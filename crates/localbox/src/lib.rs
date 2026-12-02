//! The LocalBox application layer: live wiring over the launcher library.
//!
//! - [`fetch`] — resumable, pin-aware HTTP download (Hugging Face GGUF pulls
//!   with `.partial` append-resume; llama.cpp release assets verify upstream).
//! - [`exec`] — process/socket effects: the live proxy-lifecycle ops, server
//!   spawning, the agent-environment guard, and interactive agent launch.
//! - [`live`] — launch orchestration: execute a resolved launch plan
//!   (download → server → proxy → smoke → agent), stop, and status.
//! - [`starter`] — the starter model rule: a small known model sized to the
//!   machine's memory for a first run.
//! - [`replay`] — the saved launch `serve --again` starts again unattended.

#![deny(
    unsafe_code,
    reason = "only `std_handles` uses one Win32 call, and it allows it for itself"
)]

use localx_llama_core::{LauncherVersion, RUNTIME_LLAMACPP, TARGET_LOCALBOX};

pub mod embed;
pub mod exec;
pub mod fallback;
pub mod fetch;
pub mod guided;
pub mod hf_install;
pub mod live;
pub mod manage;
pub mod migrate;
pub mod ownership;
pub mod partials;
pub mod remove;
pub mod replay;
pub mod starter;
#[allow(
    unsafe_code,
    reason = "one Win32 call; the function it exports is safe"
)]
pub mod std_handles;
pub mod update;

/// The product version shipped with this build (the repo `VERSION` file).
#[must_use]
pub fn product_version() -> &'static str {
    localbox_launcher::product_version()
}

/// The version envelope this product presents on the launcher contract.
#[must_use]
pub fn product_envelope() -> LauncherVersion {
    LauncherVersion {
        version: product_version().to_string(),
        api_version: 1,
        launcher_export_version: 1,
        supported_targets: vec![TARGET_LOCALBOX.to_string()],
        supported_runtimes: vec![RUNTIME_LLAMACPP.to_string()],
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_product_envelope_matches_the_committed_contract_fixture() {
        let pinned: serde_json::Value = serde_json::from_str(include_str!(
            "../../localbox-launcher/tests/fixtures/launcher-envelope.json"
        ))
        .unwrap();
        assert_eq!(serde_json::to_value(product_envelope()).unwrap(), pinned);
    }
}
