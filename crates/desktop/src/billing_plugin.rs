//! Whether this build has the `portal-billing` plugin, and what the plugin adds outside its page.

pub(super) const AVAILABLE: bool = cfg!(feature = "portal-billing");

/// The one-time free-tier notice, which belongs to the plugin. Sign-in itself does not.
#[cfg(feature = "portal-billing")]
pub(super) const OFFER: Option<&str> = Some(mercury_portal_billing_plugin::OFFER);
#[cfg(not(feature = "portal-billing"))]
pub(super) const OFFER: Option<&str> = None;

pub(super) const ABSENT: &str = "Billing details are not part of this build. Open Nous Portal in your browser to manage billing.";

/// Whether a slash command is offered. The two that only show Portal billing need the plugin.
pub(super) fn offers(command: &str, available: bool) -> bool {
    available || !matches!(command, "/subscription" | "/topup")
}
