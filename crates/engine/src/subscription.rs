//! Profile-scoped subscription credentials for the optional local proxy adapter.
use anyhow::{Context, Result, bail};
use std::path::Path;

/// Accounts whose subscription the pass-through adapter can attach to a request.
pub const ACCOUNTS: [&str; 2] = ["nous", "xai-oauth"];

/// The inference origin and bearer token one proxy request attaches.
#[derive(Debug, PartialEq, Eq)]
pub struct Credential {
    pub base_url: String,
    pub access_token: String,
}

/// Resolve one profile's own sign-in, renewing it when near expiry. It never borrows the upstream
/// CLI's grant, the free tier or another profile's store.
pub async fn credential(root: &Path, account: &str) -> Result<Credential> {
    match account {
        "nous" => {
            let (base_url, access_token) = crate::portal::profile_credential(root).await?;
            Ok(Credential { base_url, access_token })
        }
        "xai-oauth" => {
            let access_token = crate::accounts::access_token_in(root, account).await?;
            let provider = crate::accounts::provider(account).context("Unknown subscription account")?;
            Ok(Credential { base_url: provider.base_url.to_owned(), access_token })
        }
        other => bail!("Unsupported subscription account: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn portal_session(root: &Path, token: &str) {
        std::fs::write(
            root.join("portal-oauth.json"),
            json!({
                "access_token": token,
                "inference_base_url": crate::portal::INFERENCE,
                "expires_at": chrono::Utc::now().timestamp() + 3600,
                "scope": "inference:invoke"
            })
            .to_string(),
        )
        .unwrap();
    }

    fn xai_session(root: &Path, token: &str) {
        std::fs::write(
            root.join("accounts-oauth.json"),
            json!({"xai-oauth": {"access_token": token, "expires_at": chrono::Utc::now().timestamp() + 3600}})
                .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn the_supported_accounts_are_the_two_openai_compatible_subscriptions() {
        assert_eq!(ACCOUNTS, ["nous", "xai-oauth"]);
    }

    #[tokio::test]
    async fn a_saved_portal_session_is_attached_to_its_own_profile() {
        let mine = profile();
        let other = profile();
        portal_session(other.path(), "other-portal-token");
        assert!(credential(mine.path(), "nous").await.is_err(), "never borrow a sibling profile");
        portal_session(mine.path(), "portal-token");
        let credential = credential(mine.path(), "nous").await.unwrap();
        assert_eq!(credential.base_url, crate::portal::INFERENCE);
        assert_eq!(credential.access_token, "portal-token");
    }

    #[tokio::test]
    async fn a_missing_portal_session_names_the_sign_in_instead_of_the_free_tier() {
        let root = profile();
        let error = credential(root.path(), "nous").await.unwrap_err();
        assert!(format!("{error:#}").contains("Sign in with Nous Portal"), "{error:#}");
        assert!(!root.path().join("portal-oauth.lock").exists(), "an unsigned profile gains no lock file");
    }

    #[tokio::test]
    async fn a_saved_xai_session_uses_its_inference_origin() {
        let mine = profile();
        let other = profile();
        xai_session(other.path(), "other-xai-token");
        assert!(credential(mine.path(), "xai-oauth").await.is_err(), "never borrow a sibling profile");
        xai_session(mine.path(), "xai-token");
        let credential = credential(mine.path(), "xai-oauth").await.unwrap();
        assert_eq!(credential.base_url, "https://api.x.ai/v1");
        assert_eq!(credential.access_token, "xai-token");
    }

    #[tokio::test]
    async fn a_missing_xai_session_names_the_account_instead_of_an_upstream_cli() {
        let root = profile();
        let error = credential(root.path(), "xai-oauth").await.unwrap_err();
        assert!(format!("{error:#}").contains("Sign in to xAI"), "{error:#}");
    }

    #[tokio::test]
    async fn other_accounts_are_refused_before_any_store_is_read() {
        let root = profile();
        portal_session(root.path(), "portal-token");
        xai_session(root.path(), "xai-token");
        for account in ["openai-codex", "qwen-oauth", "minimax-oauth", "", "nous "] {
            let error = credential(root.path(), account).await.unwrap_err();
            assert_eq!(error.to_string(), format!("Unsupported subscription account: {account}"));
        }
    }
}
