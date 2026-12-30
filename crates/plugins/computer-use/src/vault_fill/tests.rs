use super::*;

// Keep test credentials in memory. A temporary profile normally uses the
// engine's plaintext fallback, and unit tests must not touch a real keychain.
pub(super) mod credential_fixture {
    use super::*;
    static VALUES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    pub fn seal_value(_: &Path, text: &str) -> Result<String> {
        let mut values = VALUES.lock().unwrap();
        values.push(text.to_owned());
        Ok(values.len().to_string())
    }

    pub fn unseal_value(id: &str) -> Result<String> {
        Ok(VALUES.lock().unwrap()[id.parse::<usize>()? - 1].clone())
    }
}

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

const RFC_SEED: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
const PASSWORD: &str = "hunter2 & secret";
const OTP_SEED: &str = "JBSWY3DPEHPK3PXP";

#[test]
fn totp_matches_the_rfc_6238_reference_codes() {
    for (now, expected) in [
        (59i64, "287082"),
        (1111111109, "081804"),
        (1111111111, "050471"),
        (1234567890, "005924"),
        (2000000000, "279037"),
        (20000000000, "353130"),
    ] {
        assert_eq!(totp(RFC_SEED, now).unwrap(), expected, "code at {now}");
    }
    assert_eq!(totp(OTP_SEED, 1700000000).unwrap(), "324550");
    assert_eq!(totp(OTP_SEED, 1700000009).unwrap(), "324550", "the code holds to the end of its 30-second step");
    assert_eq!(totp(OTP_SEED, 1700000010).unwrap(), "367665", "the next step is another code");
    assert_eq!(totp(RFC_SEED, -5).unwrap(), "755224", "a time before the epoch uses counter zero");
}

#[test]
fn base32_ignores_case_spaces_dashes_and_padding() {
    let canonical = totp(OTP_SEED, 1700000000).unwrap();
    for variant in [
        OTP_SEED.to_ascii_lowercase(),
        "JBSW Y3DP EHPK 3PXP".to_owned(),
        "JBSW-Y3DP-EHPK-3PXP".to_owned(),
        "JBSWY3DPEHPK3PXP====".to_owned(),
        " jbsw-y3dp ehpk 3pxp ".to_owned(),
    ] {
        assert_eq!(totp(&variant, 1700000000).unwrap(), canonical, "{variant:?}");
    }
    for bad in ["JBSWY3DPEHPK3PX1", "JBSW!Y3DP"] {
        assert!(totp(bad, 1700000000).is_err(), "{bad:?} is not base32");
    }
    assert!(totp("===", 0).is_err(), "an empty seed has no code");
}

#[test]
fn normalize_origin_keeps_only_the_scheme_and_authority() {
    for (input, expected) in [
        ("https://GitHub.com", "https://github.com"),
        ("https://github.com/login?next=/#top", "https://github.com"),
        ("  http://Example.test:8080/x  ", "http://example.test:8080"),
        ("http://localhost:3000", "http://localhost:3000"),
        ("https://host/path", "https://host"),
        ("https://host?x=1", "https://host"),
        ("https://host#frag", "https://host"),
        ("http://host:81?q", "http://host:81"),
        ("http://host:81#f", "http://host:81"),
    ] {
        assert_eq!(normalize_origin(input).unwrap(), expected, "{input:?}");
    }
    for bad in ["ftp://host", "github.com", "https://", "https:///path", "https://user:pw@host", "https://ho st/path", "file:///etc/passwd"] {
        assert!(normalize_origin(bad).is_err(), "{bad:?} is not an origin");
    }
}

#[test]
fn percent_encoding_leaves_the_unreserved_set_alone() {
    assert_eq!(percent_encode("azAZ09-._~"), "azAZ09-._~");
    assert_eq!(percent_encode("a b&c/d?e=f#g"), "a%20b%26c%2Fd%3Fe%3Df%23g");
    assert_eq!(percent_encode(""), "");
}

#[test]
fn save_login_seals_the_password_and_seed_at_rest() {
    let home = dir();
    let profile = home.path();
    let origin = save_login(profile, "https://Example.test/login", "agent@example.test", PASSWORD, Some(OTP_SEED)).unwrap();
    assert_eq!(origin, "https://example.test");
    let stored = std::fs::read_to_string(profile.join(STORE)).unwrap();
    assert!(!stored.contains(PASSWORD), "the password must never sit in the file: {stored}");
    assert!(!stored.contains(OTP_SEED), "the seed must never sit in the file: {stored}");
    let login = fill(profile, "https://example.test", 1700000000).unwrap();
    assert_eq!(login.secret(), PASSWORD);
    assert_eq!(login.identifier(), "agent@example.test");
    assert_eq!(login.otp(), Some("324550"));
}

#[test]
fn fill_returns_values_only_for_the_saved_origin() {
    let home = dir();
    let profile = home.path();
    save_login(profile, "https://login.example.test/sign-in", "agent@example.test", PASSWORD, None).unwrap();
    let login = fill(profile, "https://login.example.test/other/page", 1700000000).unwrap();
    assert_eq!(login.origin(), "https://login.example.test");
    assert_eq!(login.secret(), PASSWORD);
    assert_eq!(login.otp(), None);
    assert_eq!(login.fields(), 2);
    let error = fill(profile, "https://evil.example.test", 1700000000).unwrap_err().to_string();
    assert!(error.contains("No saved login for https://evil.example.test"), "{error}");
    let error = fill(profile, "http://login.example.test", 1700000000).unwrap_err().to_string();
    assert!(error.contains("No saved login for http://login.example.test"), "a scheme change is another origin: {error}");
    assert!(fill(profile, "not a url", 1700000000).is_err());
}

#[test]
fn a_saved_login_never_summarizes_or_redacts_into_its_secret() {
    let home = dir();
    let profile = home.path();
    save_login(profile, "https://login.example.test", "agent@example.test", PASSWORD, Some(OTP_SEED)).unwrap();
    let login = fill(profile, "https://login.example.test", 1700000000).unwrap();
    assert_eq!(login.fields(), 3);
    let summary = login.summary();
    assert_eq!(summary, serde_json::json!({
        "origin": "https://login.example.test",
        "filled_fields": 3,
        "identifier_filled": true,
        "otp_filled": true,
    }));
    let text = summary.to_string();
    assert!(!text.contains(PASSWORD));
    assert!(!text.contains("324550"), "the one-time code never appears in the summary: {text}");
    let page = format!(
        "password {PASSWORD} url https://login.example.test/?p={} code 324550 login agent@example.test",
        percent_encode(PASSWORD)
    );
    let masked = login.redact(&page);
    assert!(!masked.contains(PASSWORD), "{masked}");
    assert!(!masked.contains(&percent_encode(PASSWORD)), "{masked}");
    assert!(!masked.contains("324550"), "{masked}");
    assert!(masked.contains("[redacted]"), "{masked}");
    assert!(masked.contains("agent@example.test"), "the identifier is shown, not a secret: {masked}");
    assert_eq!(login.redact("nothing to mask"), "nothing to mask");
    assert_eq!(
        login.masks(),
        vec![PASSWORD.to_owned(), percent_encode(PASSWORD), "324550".to_owned()],
        "the literal form, the percent-encoded form and the code are the masked set"
    );
    assert_eq!(mask(&login.masks(), "code 324550 here"), "code [redacted] here");
    assert_eq!(mask(&[], "untouched"), "untouched", "no forms leaves the text alone");
}

#[test]
fn redaction_leaves_a_code_that_is_not_present_alone_and_masks_only_its_own_value() {
    let home = dir();
    let profile = home.path();
    save_login(profile, "http://service.example.test:8080", "operator", "alpha beta", None).unwrap();
    let login = fill(profile, "http://service.example.test:8080", 0).unwrap();
    assert_eq!(login.otp(), None);
    assert_eq!(login.fields(), 2);
    assert_eq!(login.masks(), vec!["alpha beta".to_owned(), "alpha%20beta".to_owned()], "no code means no code mask");
    assert_eq!(login.summary()["otp_filled"], false);
    assert_eq!(login.redact("alpha beta"), "[redacted]", "the space-encoded form is masked too");
    assert_eq!(login.redact("alpha%20beta"), "[redacted]");
    assert_eq!(login.redact("alpha"), "alpha", "a piece of the secret is not the secret");
    assert_eq!(login.redact("alphabeta"), "alphabeta");
}

#[test]
fn removing_a_login_forgets_its_origin_and_keeps_the_others() {
    let home = dir();
    let profile = home.path();
    save_login(profile, "https://one.example.test", "first", "secret-one", None).unwrap();
    save_login(profile, "https://two.example.test", "second", "secret-two", Some(OTP_SEED)).unwrap();
    assert_eq!(origins(profile).unwrap(), vec!["https://one.example.test", "https://two.example.test"]);
    assert!(remove_login(profile, "https://One.Example.test/path").unwrap());
    assert_eq!(origins(profile).unwrap(), vec!["https://two.example.test"]);
    assert!(fill(profile, "https://one.example.test", 0).is_err());
    assert_eq!(
        fill(profile, "https://two.example.test", 1700000000).unwrap().secret(),
        "secret-two"
    );
    assert!(!remove_login(profile, "https://one.example.test").unwrap(), "removing an absent login reports nothing removed");
    assert!(remove_login(profile, "not a url").is_err());
}

#[test]
fn saving_a_login_replaces_the_one_for_the_same_normalized_origin() {
    let home = dir();
    let profile = home.path();
    save_login(profile, "https://Example.test/one", "first", "secret-one", Some(OTP_SEED)).unwrap();
    save_login(profile, "https://example.test/two?x=1", "second", "secret-two", None).unwrap();
    assert_eq!(origins(profile).unwrap(), vec!["https://example.test"]);
    let login = fill(profile, "https://example.test", 1700000000).unwrap();
    assert_eq!(login.identifier(), "second");
    assert_eq!(login.secret(), "secret-two");
    assert_eq!(login.otp(), None, "the replaced login's seed is gone with it");
}

#[test]
fn save_login_refuses_an_incomplete_login_without_writing_one() {
    let home = dir();
    let profile = home.path();
    assert!(save_login(profile, "ftp://host", "id", "secret", None).is_err());
    assert!(save_login(profile, "https://host", "  ", "secret", None).is_err());
    assert!(save_login(profile, "https://host", "id", "", None).is_err());
    let error = save_login(profile, "https://host", "id", "secret", Some("not base32!")).unwrap_err().to_string();
    assert!(error.contains("invalid character"), "{error}");
    assert!(origins(profile).unwrap().is_empty(), "no refused save leaves a login behind");
    assert!(!profile.join(STORE).exists(), "no refused save writes the store");
    save_login(profile, "https://host", "id", "secret", Some("   ")).unwrap();
    let login = fill(profile, "https://host", 1700000000).unwrap();
    assert_eq!(login.otp(), None, "a blank seed is no seed");
    assert_eq!(login.fields(), 2);
}

#[test]
fn a_corrupt_store_and_a_missing_one_are_distinct_for_reads() {
    let home = dir();
    let profile = home.path();
    assert!(origins(profile).unwrap().is_empty());
    assert_eq!(origins(&home.path().join("absent")).unwrap(), Vec::<String>::new());
    std::fs::write(profile.join(STORE), b"{not json").unwrap();
    let error = origins(profile).unwrap_err().to_string();
    assert!(error.contains("logins file is corrupt"), "{error}");
    assert!(fill(profile, "https://host", 0).is_err());
    assert!(remove_login(profile, "https://host").is_err());
    assert!(save_login(profile, "https://host", "id", "secret", None).is_err());
}

#[test]
fn standard_base32_vectors_include_high_digits() {
    assert_eq!(base32_decode("MZXW6YTBOI======").unwrap(), b"foobar");
    assert_eq!(base32_decode("77777777").unwrap(), [255; 5]);
}

#[test]
fn only_windows_sharing_failures_are_retried() {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    assert!(retry_replace(PermissionDenied, true));
    assert!(!retry_replace(PermissionDenied, false));
    assert!(!retry_replace(NotFound, true));
    let home = tempfile::tempdir().unwrap();
    assert!(read(home.path()).is_err(), "an unreadable store must not look empty");
}

#[cfg(unix)]
#[test]
fn replacing_a_directory_reports_the_underlying_error() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("store");
    std::fs::create_dir(&target).unwrap();
    let error = write(&target, &State::default()).unwrap_err();
    assert!(error.downcast_ref::<std::io::Error>().is_some(), "{error}");
    assert!(target.is_dir());
}
