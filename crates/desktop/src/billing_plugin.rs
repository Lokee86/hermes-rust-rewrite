//! Profile switch for the optional Portal billing page, commands and promotions.

use std::path::Path;

pub(super) const AVAILABLE: bool = cfg!(feature = "portal-billing");

/// The one-time free-tier notice, which belongs to the plugin. Sign-in itself does not.
#[cfg(feature = "portal-billing")]
pub(super) const OFFER: Option<&str> = Some(mercury_portal_billing_plugin::OFFER);
#[cfg(not(feature = "portal-billing"))]
pub(super) const OFFER: Option<&str> = None;

#[cfg(feature = "portal-billing")]
pub(super) const ABSENT: &str = "Portal billing is off for this profile. Turn it on in Settings → Providers → Accounts.";
#[cfg(not(feature = "portal-billing"))]
pub(super) const ABSENT: &str = "Billing details are not part of this build. Open Nous Portal in your browser to manage billing.";

const SETTING: &str = "desktop-portal-billing.json";

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct Preference {
    disabled: bool,
    revision: u64,
}

/// A window can miss both halves of an off/on cycle between sync ticks.
/// Missing settings use the build default. Unreadable settings suppress billing.
pub(super) fn revision(root: &Path) -> Option<u64> {
    if !AVAILABLE {
        return None;
    }
    match std::fs::read(root.join(SETTING)) {
        Ok(bytes) => {
            let saved: Preference = serde_json::from_slice(&bytes).ok()?;
            (!saved.disabled).then_some(saved.revision)
        }
        Err(error) => (error.kind() == std::io::ErrorKind::NotFound).then_some(0),
    }
}

#[cfg(feature = "portal-billing")]
pub(super) fn set(root: &Path, on: bool) -> Result<(), String> {
    super::credential_files::update_json(&root.join(SETTING), |saved: &mut Preference| {
        if saved.disabled == on {
            saved.disabled = !on;
            saved.revision = saved.revision.wrapping_add(1);
        }
    })?;
    Ok(())
}

/// Serialize the once-only offer with other Desktop windows and changes to the switch.
pub(super) fn take_offer(root: &Path, expected: u64, claim: impl FnOnce() -> bool) -> bool {
    let Ok(_guard) = super::credential_files::lock_for(&root.join(SETTING), std::time::Duration::ZERO) else {
        return false;
    };
    revision(root) == Some(expected) && claim()
}

/// Whether a slash command is offered. The two that only show Portal billing need the plugin.
pub(super) fn offers(command: &str, available: bool) -> bool {
    available || !matches!(command, "/subscription" | "/topup")
}
