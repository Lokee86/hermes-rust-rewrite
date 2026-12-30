#![cfg(feature = "browser")]

#[test]
fn an_external_profile_never_saves_a_plaintext_login() {
    let dir = tempfile::tempdir().unwrap();
    let error = mercury_computer_use_plugin::vault_fill::save_login(
        dir.path(), "https://example.test", "user", "fixture-password", Some("JBSWY3DPEHPK3PXP"),
    ).unwrap_err();
    assert!(error.to_string().contains("system credential store"));
    assert!(!dir.path().join("vault-fill.json").exists());
}
