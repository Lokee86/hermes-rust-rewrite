use super::*;
use std::sync::OnceLock;
use std::time::Duration;

const PROVIDER: &str = "test-cli";
const TOKEN_BODY: &str = "abcdefghijklmnopqrstuvwxyz123456";

fn exe() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| std::env::current_exe().unwrap().to_string_lossy().into_owned())
}

fn login() -> Login {
    static LOGIN: OnceLock<Login> = OnceLock::new();
    *LOGIN.get_or_init(|| Login {
        program: exe(),
        args: &["--nocapture", "--exact", "accounts::sign_in::tests::fake_cli"],
        dir_env: "MERCURY_TEST_DIR",
        status: &["--exact", "accounts::sign_in::tests::fake_status"],
        logout: &["--exact", "accounts::sign_in::tests::fake_logout"],
    })
}

/// This test binary, re-executed as the provider's CLI: `mode` in the login directory (its working
/// directory) scripts it, so a fixture runs a real child process with no shell and no extra tool.
#[test]
fn fake_cli() {
    let Ok(mode) = std::fs::read_to_string("mode") else { return };
    match mode.trim() {
        "url" => eprintln!("Open https://claude.ai/oauth/authorize?state=ABCD to sign in"),
        "code" | "code-rejected" => {
            println!("Open https://claude.ai/oauth/authorize");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ABCD-1234");
            println!("received:{}", line.trim());
            if mode.trim() == "code-rejected" { std::process::exit(3); }
            save();
        }
        "max-code" => {
            let mut code = String::new();
            std::io::stdin().read_line(&mut code).unwrap();
            assert_eq!(code.trim(), "x".repeat(1024));
            save();
        }
        "fail" => {
            println!("the CLI refused");
            std::process::exit(3)
        }
        "fail-said" => {
            println!("Login failed: the server said no.");
            std::process::exit(3)
        }
        "fail-url" => {
            println!("Open https://claude.ai/oauth/authorize?state=ABCD to sign in");
            println!("Login failed: the server said no.");
            std::process::exit(3)
        }
        "fail-secret" => {
            println!("token sk-{TOKEN_BODY}");
            std::process::exit(3)
        }
        "confirm" => {
            save();
            println!("saved");
        }
        "nothing" => println!("done, nothing saved"),
        "secret" => {
            println!("token sk-abcdefghijklmnopqrstuvwxyz012345");
            assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_none());
            assert!(std::env::var_os("PATH").is_some());
            assert_eq!(home(), PathBuf::from(std::env::var_os("MERCURY_TEST_DIR").unwrap()));
            assert_eq!(home().canonicalize().unwrap(), std::env::current_dir().unwrap().canonicalize().unwrap());
            eprintln!("{}https://claude.ai/oauth/authorize?state=overlong", "x".repeat(100_000));
            save();
        }
        "slow" => std::thread::sleep(Duration::from_secs(60)),
        other => panic!("unknown fake CLI mode {other}"),
    }
}
fn home() -> PathBuf { std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap() }

fn save() { std::fs::write(home().join("creds.json"), b"signed in").unwrap() }

#[test]
fn fake_status() {
    if std::env::var_os("MERCURY_TEST_DIR").is_none() { return; }
    if std::fs::read("creds.json").unwrap_or_default() != b"signed in" {
        std::process::exit(1);
    }
}

#[test]
fn fake_logout() {
    if std::env::var_os("MERCURY_TEST_DIR").is_some() {
        std::fs::write("creds.json", b"signed out").unwrap();
    }
}

fn mode(root: &Path, mode: &str) {
    let dir = login_dir(root, PROVIDER);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mode"), mode).unwrap();
}

async fn start(root: &Path) -> SignIn { SignIn::start_spec(root, PROVIDER, login()).await.expect("the fake CLI starts") }

async fn next(sign_in: &mut SignIn) -> Step {
    tokio::time::timeout(Duration::from_secs(60), sign_in.next()).await.expect("the CLI answered")
}

async fn events(sign_in: &mut SignIn) -> Vec<Event> {
    let mut events = vec![];
    while let Step::Event(event) = next(sign_in).await { events.push(event); }
    events
}

async fn url(sign_in: &mut SignIn) -> Option<String> {
    match next(sign_in).await {
        Step::Event(event) => Some(event.url),
        Step::Exited(_) => None,
    }
}

/// The end of an attempt, after every line it prints on the way.
async fn outcome(sign_in: &mut SignIn) -> Outcome {
    loop {
        if let Step::Exited(outcome) = next(sign_in).await { return outcome; }
    }
}

#[tokio::test]
async fn a_cli_that_is_not_installed_is_reported_as_missing() {
    let root = tempfile::tempdir().unwrap();
    assert_eq!(Start::Missing.to_string(), "The provider CLI is not installed");
    assert_eq!(Start::Unsupported.to_string(), "This provider signs in from its own terminal");
    assert_eq!(Start::Failed("unavailable".into()).to_string(), "unavailable");
    let missing = Login { program: "mercury-no-such-cli", ..login() };
    assert!(matches!(SignIn::start_spec(root.path(), PROVIDER, missing).await, Err(Start::Missing)));
    // An installed but unusable executable is a launch error, not a missing CLI.
    let invalid = root.path().join("invalid-provider.exe");
    std::fs::write(&invalid, b"invalid executable").unwrap();
    let broken = Login { program: invalid.to_string_lossy().into_owned().leak(), ..login() };
    assert!(matches!(SignIn::start_spec(root.path(), PROVIDER, broken).await, Err(Start::Failed(_))));
    // A provider without a declared login keeps its terminal flow instead.
    assert!(matches!(SignIn::start(root.path(), "qwen-oauth").await, Err(Start::Unsupported)));
}

#[tokio::test]
async fn a_printed_sign_in_page_is_surfaced_without_its_punctuation() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "url");
    let mut sign_in = start(root.path()).await;
    assert_eq!(url(&mut sign_in).await.as_deref(), Some("https://claude.ai/oauth/authorize?state=ABCD"));
    assert_eq!(outcome(&mut sign_in).await, Outcome::Unconfirmed, "a clean exit with no saved login is not a sign-in");
}
#[tokio::test]
async fn a_pasted_code_reaches_the_cli_and_a_saved_login_confirms_the_attempt() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "code");
    let mut sign_in = start(root.path()).await;
    assert_eq!(url(&mut sign_in).await.as_deref(), Some("https://claude.ai/oauth/authorize"));
    sign_in.submit("ABCD-1234").await.unwrap();
    let seen = events(&mut sign_in).await;
    assert!(seen.is_empty(), "a code echoed by the CLI must never reach the card");
    assert!(login_dir(root.path(), PROVIDER).join("creds.json").is_file());
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(status) if status.logged_in));
}

#[test]
fn sign_in_diagnostics_strip_links_before_truncating() {
    assert_eq!(failure_line("Sign-in failed HTTPS://example.test/?state=fixture"), Some("Sign-in failed".into()));
    assert_eq!(failure_line("Code: "), None);
    assert_eq!(failure_line("Waiting…"), None);
    assert_eq!(failure_line(&"字".repeat(301)).unwrap(), "字".repeat(300));
}

#[tokio::test]
async fn a_failed_cli_cannot_echo_a_pasted_code_in_its_error() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "code-rejected");
    let mut sign_in = start(root.path()).await;
    assert!(url(&mut sign_in).await.is_some());
    sign_in.submit("ABCD-1234").await.unwrap();
    assert_eq!(outcome(&mut sign_in).await, Outcome::Failed { code: Some(3), message: None });
}

#[tokio::test]
async fn an_empty_code_is_refused_before_it_reaches_the_cli() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "code");
    let mut sign_in = start(root.path()).await;
    assert!(sign_in.submit("   ").await.is_err());
    assert!(sign_in.submit("a\nb").await.is_err());
    assert!(sign_in.submit(&"x".repeat(1025)).await.is_err());
    sign_in.submit("ABCD-1234").await.unwrap();
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(_)));
    mode(root.path(), "max-code");
    let mut sign_in = start(root.path()).await;
    sign_in.submit(&"x".repeat(1024)).await.unwrap();
    assert!(format!("{sign_in:?}").contains(PROVIDER));
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(_)));
}

#[tokio::test]
async fn a_cli_that_stops_reports_its_own_last_line() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "fail-said");
    let mut sign_in = start(root.path()).await;
    assert_eq!(
        outcome(&mut sign_in).await,
        Outcome::Failed { code: Some(3), message: Some("Login failed: the server said no.".into()) }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_cli_without_output_keeps_the_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let quiet = Login {
        program: "/bin/sh",
        args: &["-c", "exit 3"],
        ..login()
    };
    let mut sign_in = SignIn::start_spec(root.path(), PROVIDER, quiet).await.expect("the quiet CLI starts");
    assert_eq!(outcome(&mut sign_in).await, Outcome::Failed { code: Some(3), message: None });
}

#[tokio::test]
async fn a_failed_cli_waits_for_the_final_reader_before_reporting() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "fail-said");
    let mut sign_in = start(root.path()).await;
    sign_in.exit = Some(sign_in.child.wait().await);
    // Hold a reader open beyond process exit, independent of OS pipe scheduling.
    let (reader, pages) = async_channel::bounded(1);
    sign_in.pages = pages;
    sign_in.last_line = Arc::new(Mutex::new(Some(String::new())));
    let line = sign_in.last_line.clone();
    let mut result = std::pin::pin!(sign_in.next());
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut result).await.is_err());
    *line.lock().unwrap() = Some("Final diagnostic".into());
    drop(reader);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), result).await.unwrap(),
        Step::Exited(Outcome::Failed { code: Some(3), message: Some("Final diagnostic".into()) }),
    );
}

#[tokio::test]
async fn a_failed_cli_never_offers_its_sign_in_page() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "fail-url");
    let mut sign_in = start(root.path()).await;
    let status = sign_in.child.wait().await;
    sign_in.exit = Some(status);
    assert_eq!(
        next(&mut sign_in).await,
        Step::Exited(Outcome::Failed { code: Some(3), message: Some("Login failed: the server said no.".into()) }),
        "the failed CLI's page stays hidden even after its exit was seen"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_helper_holding_a_failed_clis_output_open_does_not_hold_up_the_outcome() {
    let root = tempfile::tempdir().unwrap();
    let lingering = Login {
        program: "/bin/sh",
        args: &["-c", "echo 'Login failed: the server said no.'; (read x <&0) & exit 3"],
        ..login()
    };
    let mut sign_in = SignIn::start_spec(root.path(), PROVIDER, lingering).await.expect("the lingering CLI starts");
    let started = std::time::Instant::now();
    let result = outcome(&mut sign_in).await;
    assert_eq!(result, Outcome::Failed { code: Some(3), message: Some("Login failed: the server said no.".into()) });
    assert!(started.elapsed() < Duration::from_secs(5), "the wait for the reader is bounded");
    drop(sign_in);
}

#[tokio::test]
async fn a_failed_clis_last_line_is_redacted() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "fail-secret");
    let mut sign_in = start(root.path()).await;
    let Outcome::Failed { message: Some(message), .. } = outcome(&mut sign_in).await else { panic!("failed with a message") };
    assert!(message.contains("[REDACTED]") && !message.contains(TOKEN_BODY), "{message}");
}

#[tokio::test]
async fn cancelling_stops_the_cli_and_ends_the_attempt() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "slow");
    let mut sign_in = start(root.path()).await;
    sign_in.cancel();
    assert_eq!(next(&mut sign_in).await, Step::Exited(Outcome::Cancelled));
}

#[tokio::test]
async fn a_retry_keeps_the_login_directory_and_what_it_holds() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "url");
    let mut first = start(root.path()).await;
    assert!(url(&mut first).await.is_some());
    let dir = first.dir.clone();
    std::fs::write(dir.join("half-written"), b"kept").unwrap();
    drop(first);
    mode(root.path(), "confirm");
    let mut second = start(root.path()).await;
    assert_eq!(second.dir, dir, "a retry signs the same account in the same directory");
    assert_eq!(std::fs::read(dir.join("half-written")).unwrap(), b"kept");
    assert!(matches!(outcome(&mut second).await, Outcome::SignedIn(_)));
}
#[tokio::test]
async fn two_profiles_keep_separate_login_directories() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    assert_ne!(login_dir(first.path(), PROVIDER), login_dir(second.path(), PROVIDER));
    mode(first.path(), "confirm");
    let mut sign_in = start(first.path()).await;
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(_)));
    assert!(login_dir(first.path(), PROVIDER).join("creds.json").is_file());
    assert!(!login_dir(second.path(), PROVIDER).join("creds.json").exists(), "another profile's attempt wrote nothing");
}

#[tokio::test]
async fn the_cli_gets_no_secret_environment_and_its_output_is_redacted() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "secret");
    let mut sign_in = start(root.path()).await;
    assert!(events(&mut sign_in).await.is_empty());
    assert!(matches!(outcome(&mut sign_in).await, Outcome::SignedIn(_)));
}

#[tokio::test]
async fn status_requires_provider_confirmation_in_the_selected_profile() {
    let mut account = provider("claude-code").unwrap().clone();
    let spec = account.login.unwrap();
    assert_eq!(spec.args, &["auth", "login"]);
    assert_eq!(spec.status, &["auth", "status"]);
    assert_eq!(spec.logout, &["auth", "logout"]);
    assert_eq!(spec.dir_env, "CLAUDE_CONFIG_DIR");
    account.id = PROVIDER;
    account.login = Some(login());
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    mode(root.path(), "nothing");
    let dir = login_dir(root.path(), PROVIDER);
    std::fs::write(dir.join("creds.json"), b"{}").unwrap();
    assert_eq!(outcome(&mut start(root.path()).await).await, Outcome::Unconfirmed);
    assert!(!cli_connected(root.path(), &account).await);
    mode(root.path(), "confirm");
    assert!(matches!(outcome(&mut start(root.path()).await).await, Outcome::SignedIn(_)));
    assert!(cli_connected(root.path(), &account).await);
    assert!(!cli_connected(other.path(), &account).await);
    assert!(!cli_disconnect(other.path(), &account).await);
    assert!(!login_dir(other.path(), PROVIDER).exists());
    assert!(checked_dir(root.path(), "../other", true).is_err());
    assert!(cli_disconnect(root.path(), &account).await);
    assert!(!cli_connected(root.path(), &account).await);
    let device = provider("openai-codex").unwrap();
    assert!(!cli_connected(root.path(), device).await);
    assert!(!cli_disconnect(root.path(), device).await);
}

#[cfg(unix)]
#[test]
fn login_directory_cannot_be_redirected_to_another_profile() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(other.path(), root.path().join("cli-logins")).unwrap();
    assert!(checked_dir(root.path(), PROVIDER, true).is_err());
    assert!(!other.path().join(PROVIDER).exists());
}

#[test]
fn only_a_provider_authorization_link_can_reach_the_card() {
    let page = "https://claude.ai/oauth/authorize?state=private";
    assert_eq!(sign_in_url(&format!("Visit <{page}>.")).as_deref(), Some(page));
    let debug = format!("{:?}", Event { url: page.into() });
    assert!(debug.contains("Event") && !debug.contains("private"));
    for link in [
        "https://example.org/oauth/authorize", "https://claude.ai/other", "http://claude.ai/oauth/authorize",
        "https://claude.ai:8443/oauth/authorize", "https://user@claude.ai/oauth/authorize",
        "https://:secret@claude.ai/oauth/authorize", "https://", "no page",
    ] {
        assert!(sign_in_url(link).is_none(), "{link}");
    }
}

#[tokio::test]
async fn exit_drains_a_final_page_but_cancel_does_not_reveal_it() {
    let root = tempfile::tempdir().unwrap();
    mode(root.path(), "url");
    let mut child = start(root.path()).await;
    child.exit = Some(child.child.wait().await);
    assert_eq!(url(&mut child).await.as_deref(), Some("https://claude.ai/oauth/authorize?state=ABCD"));
    assert_eq!(outcome(&mut child).await, Outcome::Unconfirmed);
    let mut child = start(root.path()).await;
    child.exit = Some(child.child.wait().await);
    child.cancel();
    assert_eq!(next(&mut child).await, Step::Exited(Outcome::Cancelled));
}

#[tokio::test]
async fn a_long_cli_line_cannot_supply_a_partial_link_or_hide_the_next_one() {
    let page = "https://claude.ai/oauth/authorize";
    let line = |n: usize| format!("{}{page}"," ".repeat(n - page.len()));
    let text = format!("{}\n{}\n{}\n{page}?state=next\n", line(8191), line(8192), line(16400));
    let (tx, rx) = async_channel::unbounded();
    let last_line = Arc::new(Mutex::new(Some(String::new())));
    read_pages(text.as_bytes(), tx, last_line).await;
    let pages: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok().map(|p| p.url)).collect();
    assert_eq!(pages, [page, &format!("{page}?state=next")]);
}
