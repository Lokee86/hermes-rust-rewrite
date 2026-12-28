use super::*;
use mercury_engine::settings::ProfileSettings;
use serde_json::json;
use std::{io::{Read, Write}, net::TcpListener};

const SECRET: &str = "fixture-value-not-a-key";

fn feed_document() -> String {
    json!({
        "version": 1,
        "services": { "research-team": { "pins": { "approval_mode": "manual", "redact_secrets": true } } },
        "profiles": { "alpha": { "service": "research-team", "pins": { "approval_mode": "off" }, "api_key": SECRET } },
        "distributions": [{ "name": "research", "source": "/srv/distributions/research", "version": "1.2.0" }, { "name": "plain", "source": "/srv/distributions/plain" }],
        "api_key": SECRET
    })
    .to_string()
}

fn feed_file(dir: &Path, body: &str) -> String {
    let path = dir.join("feed.json");
    fs::write(&path, body).unwrap();
    path.display().to_string()
}

struct Static(String);

impl Fetch for Static {
    fn get(&self, url: &str) -> Result<String> {
        assert_eq!(url, "https://fleet.example/feed.json", "the fixture answers only its own URL");
        Ok(self.0.clone())
    }
}

fn serve(status: &'static str, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 2048];
            let _ = stream.read(&mut buffer);
            let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{address}/feed.json")
}

fn store_with(profile: &str) -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let store = home.path().join("store");
    mercury_library::Library::open(&store).unwrap();
    let registry = mercury_library::Library::open(&store).unwrap().registry().unwrap();
    if profile != "default" {
        registry.create_profile(profile).unwrap();
    }
    (home, store)
}

#[test]
fn a_feed_argument_is_a_path_an_https_url_or_a_loopback_plaintext_url() {
    assert_eq!(feed_source("https://fleet.example/feed.json").unwrap(), FeedSource::Url("https://fleet.example/feed.json".into()));
    for raw in ["http://127.0.0.1:8080/feed.json", "http://localhost/feed.json", "http://[::1]:9/feed.json", "http://[::1]/feed.json"] {
        assert_eq!(feed_source(raw).unwrap(), FeedSource::Url(raw.into()), "{raw}");
    }
    assert_eq!(feed_source("/srv/feeds/fleet.json").unwrap(), FeedSource::Path(PathBuf::from("/srv/feeds/fleet.json")));
    for raw in ["http://fleet.example/feed.json", "http://127.0.0.1.example/feed.json", "http://user@127.0.0.1/feed.json", "http://localhost:notaport/feed.json", "ftp://fleet.example/feed.json"] {
        let error = format!("{:#}", feed_source(raw).unwrap_err());
        assert!(error.contains("management feed must be") || error.contains("loopback"), "{raw}: {error}");
    }
}

#[test]
fn a_feed_document_is_read_from_a_path_or_a_fetched_url() {
    let home = tempfile::tempdir().unwrap();
    let feed = read_feed(&feed_source(&feed_file(home.path(), &feed_document())).unwrap(), &Https).unwrap();
    assert_eq!(feed.version, 1);
    assert_eq!(feed.distributions.len(), 2);
    assert_eq!(feed.services["research-team"].pins["approval_mode"], json!("manual"));

    let fetched = read_feed(&feed_source("https://fleet.example/feed.json").unwrap(), &Static(feed_document())).unwrap();
    assert_eq!(fetched, feed, "a fetched document equals the local one");

    let missing = read_feed(&feed_source(&home.path().join("absent.json").display().to_string()).unwrap(), &Https).unwrap_err();
    assert!(format!("{missing:#}").contains("Could not read the management feed at"), "{missing:#}");
    let broken = read_feed(&feed_source(&feed_file(home.path(), "not json")).unwrap(), &Https).unwrap_err();
    assert!(format!("{broken:#}").contains("not a valid JSON document"), "{broken:#}");
    let newer = read_feed(&feed_source(&feed_file(home.path(), r#"{"version":2}"#)).unwrap(), &Https).unwrap_err();
    assert_eq!(format!("{newer:#}"), "Unsupported management feed version 2");
}

#[test]
fn a_malformed_feed_keeps_the_previous_profile_layer_and_omits_private_values() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    refresh(root, "alpha", &feed_file(root, &feed_document()), &Https).unwrap();
    let installed = root.join(managed::REMOTE_DOCUMENT);
    let before = fs::read(&installed).unwrap();
    let bad = json!({"version":SECRET}).to_string();
    let failed = refresh(root, "alpha", &feed_file(root, &bad), &Https).unwrap_err();
    let diagnostic = format!("{failed:#}");
    assert!(!diagnostic.contains(SECRET));
    assert!(diagnostic.contains("not a valid JSON document"));
    assert!(diagnostic.contains("line 1"));
    assert_eq!(fs::read(&installed).unwrap(), before);
}

#[test]
fn duplicate_feed_map_entries_preserve_the_previous_layer_and_private_diagnostics() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    refresh(root, "alpha", &feed_file(root, &feed_document()), &Https).unwrap();
    let installed = root.join(managed::REMOTE_DOCUMENT);
    let before = fs::read(&installed).unwrap();
    let entries = [
        r#""services":{"research-team":{"pins":{"approval_mode":"manual"}},"research-team":{}}"#,
        r#""profiles":{"alpha":{"pins":{"approval_mode":"manual"}},"alpha":{}}"#,
        r#""services":{"research-team":{"pins":{"approval_mode":"manual","approval_mode":"off"}}}"#,
        r#""profiles":{"alpha":{"pins":{"approval_mode":"manual","approval_mode":null}}}"#,
        r#""profiles":{"alpha":{"pins":{"approval_mode":"manual","approval\u005fmode":"off"}}}"#,
        r#""profiles":{"alpha":{"pins":{"approval_mode":"off","approval_mode":"manual"}}}"#,
        r#""services":{"fixture-value-not-a-key":{},"fixture-value-not-a-key":{}}"#,
    ];
    for entry in entries {
        let body = format!(r#"{{"version":1,{entry},"api_key":"{SECRET}"}}"#);
        let path = feed_file(root, &body);
        for (source, fetch) in [(&*path, &Https as &dyn Fetch), ("https://fleet.example/feed.json", &Static(body.clone()))] {
            let error = refresh(root, "alpha", source, fetch).unwrap_err();
            let diagnostic = format!("{error:#}");
            assert!(diagnostic.contains("not a valid JSON document"), "{diagnostic}");
            assert!(diagnostic.contains("line 1"), "{diagnostic}");
            assert!(!diagnostic.contains(SECRET), "{diagnostic}");
            assert_eq!(fs::read(&installed).unwrap(), before, "{entry}");
        }
    }
}

#[test]
fn feed_maps_require_objects_and_accept_missing_or_empty_maps() {
    for body in [r#"{"version":1}"#, r#"{"version":1,"services":{},"profiles":{"alpha":{"pins":{}}}}"#] {
        let feed: Feed = serde_json::from_str(body).unwrap();
        assert!(pins_for(&feed, "alpha").unwrap().1.is_empty());
    }
    for entry in [r#""services":[]"#, r#""profiles":[]"#, r#""services":{"s":{"pins":[]}}"#, r#""profiles":{"alpha":{"pins":[]}}"#] {
        let error = serde_json::from_str::<Feed>(&format!(r#"{{"version":1,{entry}}}"#)).unwrap_err();
        assert!(error.to_string().contains("a map with unique keys"), "{error}");
    }
}

#[test]
fn changing_a_damaged_remote_layer_omits_its_values_and_leaves_it_in_place() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let installed = root.join(managed::REMOTE_DOCUMENT);
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    let bad = json!({"enabled":SECRET,"origin":"local"}).to_string();
    fs::write(&installed, &bad).unwrap();
    let failed = set_enabled(root, "alpha", false).unwrap_err();
    let diagnostic = format!("{failed:#}");
    assert!(!diagnostic.contains(SECRET));
    assert!(diagnostic.contains("Could not read the remote configuration"));
    assert!(diagnostic.contains("line 1"));
    assert_eq!(fs::read_to_string(&installed).unwrap(), bad);
}

#[test]
fn feed_limits_apply_to_files_and_custom_fetchers_before_replacing_pins() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let mut body = feed_document();
    // Keep the documented 16 MiB boundary independent of the implementation.
    body.push_str(&" ".repeat(16_777_216 - body.len()));
    let path = feed_file(root, &body);
    refresh(root, "alpha", &path, &Https).unwrap();
    let installed = root.join(managed::REMOTE_DOCUMENT);
    let before = fs::read(&installed).unwrap();
    body = body.replacen("alpha", "bravo", 1);
    body.push(' ');
    let oversized = feed_file(root, &body);
    let refused = refresh(root, "alpha", &oversized, &Https).unwrap_err();
    assert!(format!("{refused:#}").contains("too large"));
    let refused = refresh(root, "alpha", "https://fleet.example/feed.json", &Static(body)).unwrap_err();
    assert!(format!("{refused:#}").contains("too large"));
    assert_eq!(fs::read(&installed).unwrap(), before);
}

#[test]
fn the_reader_stops_after_the_first_excess_byte_and_keeps_failures_private() {
    let mut input = std::io::repeat(b' ').take(MAX_FEED_BYTES as u64 + 2);
    let error = feed_text(&mut input).unwrap_err();
    assert!(error.to_string().contains("too large"));
    assert_eq!(input.limit(), 1);
    assert!(feed_text(&[0xff][..]).unwrap_err().to_string().contains("UTF-8"));

    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other(SECRET))
        }
    }
    let error = feed_text(Broken).unwrap_err();
    assert!(!format!("{error:#}").contains(SECRET));
}

#[test]
fn the_feed_client_bounds_a_response_without_a_content_length() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 2048];
        let received = stream.read(&mut request).unwrap();
        assert!(received > 0);
        stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
        let mut body = std::io::repeat(b' ').take(MAX_FEED_BYTES as u64 + 1);
        std::io::copy(&mut body, &mut stream).unwrap();
    });
    let result = Https.get(&format!("http://{address}/feed.json?key={SECRET}"));
    // A client that returns without connecting leaves the peer in accept().
    // Check the client outcome before waiting for a completed transfer.
    let Err(error) = result else { panic!("An oversized response was accepted") };
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("too large"));
    assert!(!diagnostic.contains(SECRET));
    peer.join().unwrap();
}

#[test]
fn a_partial_response_cannot_replace_the_installed_layer_even_when_it_parses() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    refresh(root, "alpha", &feed_file(root, &feed_document()), &Https).unwrap();
    let installed = root.join(managed::REMOTE_DOCUMENT);
    let before = fs::read(&installed).unwrap();
    for status in ["206 Partial Content", "200 OK\r\nContent-Range: bytes 0-12/40"] {
        let url = serve(status, r#"{"version":1}"#);
        let source = format!("{url}?key={SECRET}");
        let error = refresh(root, "alpha", &source, &Https).unwrap_err();
        assert_eq!(format!("{error:#}"), format!("The management feed at {} returned partial content", managed::source_label(&url)));
        assert_eq!(fs::read(&installed).unwrap(), before);
    }
}

#[test]
fn the_https_fetcher_reads_a_successful_body_and_refuses_an_error_status() {
    let body = feed_document();
    let url = serve("200 OK", Box::leak(body.clone().into_boxed_str()));
    assert_eq!(Https.get(&url).unwrap(), body);
    let url = serve("503 Service Unavailable", "{}");
    assert_eq!(format!("{:#}", Https.get(&url).unwrap_err()), format!("The management feed at {} answered 503", managed::source_label(&url)));
}

#[test]
fn a_feed_url_is_private_after_refresh_and_in_diagnostics() {
    let home = tempfile::tempdir().unwrap();
    let url = serve("200 OK", Box::leak(feed_document().into_boxed_str()));
    let source = format!("{url}?key=private-value");
    let summary = refresh(home.path(), "alpha", &source, &Https).unwrap();
    assert_eq!(summary.origin, url.trim_end_matches("/feed.json"));
    let saved = std::fs::read_to_string(home.path().join(managed::REMOTE_DOCUMENT)).unwrap();
    assert!(!saved.contains("private-value"));
    assert!(!text(&summary).contains("private-value"));
    assert_eq!(managed::source_label("https://user:private-value@fleet.example/org/key?q=test#token"), "https://fleet.example");
    assert_eq!(managed::source_label("ftp://private.example/feed"), "remote source");
    assert_eq!(managed::source_label("https://[invalid"), "remote source");
    let url = serve("503 Service Unavailable", "{}");
    let error = Https.get(&format!("{url}?key=private-value")).unwrap_err();
    assert!(!format!("{error:#}").contains("private-value"));
}

#[test]
fn a_profiles_pins_are_its_services_with_its_own_on_top() {
    let feed: Feed = serde_json::from_str(&feed_document()).unwrap();
    let (service, pins) = pins_for(&feed, "alpha").unwrap();
    assert_eq!(service.as_deref(), Some("research-team"));
    assert_eq!(
        pins,
        BTreeMap::from([("approval_mode".to_owned(), json!("off")), ("redact_secrets".to_owned(), json!(true))]),
        "the profile overrides its service on the shared setting"
    );
    let (service, pins) = pins_for(&feed, "beta").unwrap();
    assert_eq!((service, pins.len()), (None, 0), "a profile the feed does not name has no pins");

    let broken: Feed = serde_json::from_str(&json!({ "version": 1, "profiles": { "alpha": { "service": "absent" } } }).to_string()).unwrap();
    assert_eq!(format!("{:#}", pins_for(&broken, "alpha").unwrap_err()), "The feed does not define the service absent that profile alpha selects");
}

#[test]
fn refresh_installs_the_remote_layer_and_names_only_setting_keys() {
    let (_home, store) = store_with("alpha");
    let root = store.join("profiles/alpha");
    let feed = feed_file(&store, &feed_document());
    let summary = refresh(&root, "alpha", &feed, &Https).unwrap();
    assert_eq!(summary.pins, vec!["approval_mode".to_owned(), "redact_secrets".to_owned()]);
    assert_eq!(summary.service.as_deref(), Some("research-team"));
    assert!(summary.enabled);
    assert!(summary.problems.is_empty());
    let rendered = text(&summary);
    assert_eq!(
        rendered,
        format!("Enabled remote configuration for alpha from {feed} (service research-team)\n  pinned: approval_mode, redact_secrets\n"),
        "{rendered}"
    );
    assert!(!rendered.contains(SECRET), "a report names no pinned value: {rendered}");

    let settings = ProfileSettings::load(&root).unwrap();
    assert_eq!((settings.approval_mode.as_str(), settings.redact_secrets), ("off", true), "the profile's pin wins over its service's");
    let report = mercury_engine::settings::managed::report(&root).unwrap();
    let source = report.entries.iter().find(|entry| entry.key == "redact_secrets").unwrap().source.clone();
    assert_eq!(source, format!("remote configuration from {feed}"));
}

#[test]
fn an_invalid_pin_is_reported_by_key_and_the_valid_ones_still_apply() {
    let (_home, store) = store_with("alpha");
    let root = store.join("profiles/alpha");
    let feed = feed_file(&store, &json!({ "version": 1, "services": { "s": { "pins": { "approval_mode": "manual", "nope": SECRET } } }, "profiles": { "alpha": { "service": "s" } } }).to_string());
    let summary = refresh(&root, "alpha", &feed, &Https).unwrap();
    assert_eq!(summary.pins, vec!["approval_mode".to_owned()], "the registry refused the unknown setting");
    assert_eq!(summary.problems, vec![format!("remote configuration from {feed}: ignored setting 'nope'")]);
    let rendered = text(&summary);
    assert!(rendered.contains("  warning: "), "{rendered}");
    assert!(!rendered.contains(SECRET), "the refused value is never echoed: {rendered}");
    assert_eq!(ProfileSettings::load(&root).unwrap().approval_mode, "manual");
}

#[test]
fn disabling_the_layer_returns_the_operators_stored_settings() {
    let (_home, store) = store_with("alpha");
    let root = store.join("profiles/alpha");
    let alpha = mercury_library::Library::open(&root).unwrap();
    ProfileSettings::update_dotted(&alpha, "approval_mode", json!("manual")).unwrap();
    let stored = fs::read(root.join("agent-settings.json")).unwrap();
    let feed = feed_file(&store, &feed_document());
    refresh(&root, "alpha", &feed, &Https).unwrap();
    assert_eq!(ProfileSettings::load(&root).unwrap().approval_mode, "off");

    let disabled = set_enabled(&root, "alpha", false).unwrap();
    assert!(!disabled.enabled);
    assert_eq!(text(&disabled), format!("Disabled remote configuration for alpha from {feed}\n"), "a disabled layer pins nothing");
    assert_eq!(ProfileSettings::load(&root).unwrap().approval_mode, "manual", "the operator's own value applies again");
    assert_eq!(fs::read(root.join("agent-settings.json")).unwrap(), stored, "disabling the plugin never rewrote the operator's settings");

    let enabled = set_enabled(&root, "alpha", true).unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.pins, vec!["approval_mode".to_owned(), "redact_secrets".to_owned()]);
    assert_eq!(ProfileSettings::load(&root).unwrap().approval_mode, "off", "enabling applies the installed pins again");

    let (_home, store) = store_with("beta");
    let error = set_enabled(&store.join("profiles/beta"), "beta", false).unwrap_err();
    assert_eq!(format!("{error:#}"), "No remote configuration is installed for beta");
}

#[test]
fn the_feed_lists_its_distributions_and_installs_one_by_name() {
    let home = tempfile::tempdir().unwrap();
    let distribution = home.path().join("dist");
    fs::create_dir_all(&distribution).unwrap();
    fs::write(distribution.join("distribution.yaml"), "name: research\nversion: 1.2.0\n").unwrap();
    fs::write(distribution.join("SOUL.md"), "Research.\n").unwrap();
    let feed = feed_file(home.path(), &json!({ "version": 1, "distributions": [{ "name": "research", "source": junction(&distribution), "version": "1.2.0" }] }).to_string());

    let listed = distributions(&feed, &Https).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].name.as_str(), listed[0].version.as_str()), ("research", "1.2.0"));

    let store = home.path().join("store");
    let report = install(&store, &feed, "research", &Https).unwrap();
    assert_eq!((report.name.as_str(), report.written.clone()), ("research", vec!["SOUL.md".to_owned()]));
    assert!(store.join("profiles/research/SOUL.md").is_file(), "the distribution lands in the store");

    let error = install(&store, &feed, "absent", &Https).unwrap_err();
    assert_eq!(format!("{error:#}"), "The feed does not offer a distribution named absent");
}

#[test]
fn install_requires_a_unique_match_before_opening_the_store() {
    let home = tempfile::tempdir().unwrap();
    let store = home.path().join("store");
    let distribution = home.path().join("dist");
    fs::create_dir_all(&distribution).unwrap();
    fs::write(distribution.join("distribution.yaml"), "name: plain\nversion: 1.0.0\n").unwrap();
    fs::write(distribution.join("SOUL.md"), "Plain.\n").unwrap();
    let make_feed = |first: &str, last: &str| {
        feed_file(home.path(), &json!({
            "version": 1,
            "distributions": [
                {"name": "research", "source": first},
                {"name": "plain", "source": junction(&distribution)},
                {"name": "research", "source": last}
            ]
        }).to_string())
    };
    for (first, last) in [("private-a", "private-b"), ("private-b", "private-a")] {
        let feed = make_feed(first, last);
        let error = install(&store, &feed, "research", &Https).unwrap_err();
        assert_eq!(format!("{error:#}"), "The feed offers multiple distributions named research");
        let args = ["install".to_owned(), feed, "research".to_owned()];
        let command_error = execute(&args, &Https).unwrap_err();
        assert_eq!(format!("{command_error:#}"), format!("{error:#}"));
        assert!(!store.exists());
    }
    let feed = make_feed("private-a", "private-b");
    assert_eq!(install(&store, &feed, "plain", &Https).unwrap().name, "plain");
}

fn junction(path: &Path) -> String {
    path.display().to_string()
}

#[test]
fn the_command_word_reads_feeds_refreshes_disables_and_installs() {
    let home = tempfile::tempdir().unwrap();
    let store = home.path().join("store");
    mercury_library::Library::open(&store).unwrap();
    mercury_library::Library::open(&store).unwrap().registry().unwrap().create_profile("alpha").unwrap();
    let feed = feed_file(home.path(), &feed_document());
    let data = store.display().to_string();
    let words = |list: &[&str]| list.iter().map(|word| word.to_string()).collect::<Vec<String>>();

    let listing = execute(&words(&["feed", &feed]), &Https).unwrap();
    assert_eq!(listing, "research 1.2.0\t/srv/distributions/research\nplain -\t/srv/distributions/plain\n", "{listing}");
    assert_eq!(execute(&words(&["feed", &feed, "--data-dir", &data]), &Https).unwrap(), listing, "a store option is accepted for every command");

    let refreshed = execute(&words(&["refresh", &feed, "--data-dir", &data, "--profile", "alpha"]), &Https).unwrap();
    assert_eq!(refreshed, text(&refresh(&store.join("profiles/alpha"), "alpha", &feed, &Https).unwrap()), "{refreshed}");
    let disabled = execute(&words(&["disable", "--data-dir", &data, "--profile", "alpha"]), &Https).unwrap();
    assert!(disabled.starts_with("Disabled remote configuration for alpha from "), "{disabled}");
    let enabled = execute(&words(&["enable", "--data-dir", &data, "--profile", "alpha"]), &Https).unwrap();
    assert!(enabled.starts_with("Enabled remote configuration for alpha from "), "{enabled}");

    let default_profile = execute(&words(&["refresh", &feed, "--data-dir", &data]), &Https).unwrap();
    assert!(default_profile.starts_with("Enabled remote configuration for default from "), "{default_profile}");

    let distribution = home.path().join("dist");
    fs::create_dir_all(&distribution).unwrap();
    fs::write(distribution.join("distribution.yaml"), "name: plain\nversion: 0.1.0\n").unwrap();
    fs::write(distribution.join("SOUL.md"), "Plain.\n").unwrap();
    let local = feed_file(home.path(), &json!({ "version": 1, "distributions": [{ "name": "plain", "source": junction(&distribution) }] }).to_string());
    let installed = execute(&words(&["install", &local, "plain", "--data-dir", &data]), &Https).unwrap();
    let source = installed.strip_prefix("Installed plain 0.1.0 from ").unwrap().strip_suffix('\n').unwrap();
    assert_eq!(fs::canonicalize(source).unwrap(), distribution.canonicalize().unwrap());

    assert_eq!(execute(&words(&[]), &Https).unwrap(), HELP.to_owned());
    assert_eq!(execute(&words(&["--help"]), &Https).unwrap(), HELP.to_owned());
    assert_eq!(execute(&words(&["wibble"]), &Https).unwrap(), HELP.to_owned());
    let missing = run(words(&["refresh"]).into_iter()).unwrap_err();
    assert!(format!("{missing:#}").contains("--help"), "{missing:#}");
    let torn = execute(&words(&["--data-dir"]), &Https).unwrap_err();
    assert!(format!("{torn:#}").contains("--data-dir requires a path"));
    let torn = execute(&words(&["--profile"]), &Https).unwrap_err();
    assert!(format!("{torn:#}").contains("--profile requires a profile name"));
    let absent = execute(&words(&["refresh", &feed, "--data-dir", &data, "--profile", "beta"]), &Https).unwrap_err();
    assert!(format!("{absent:#}").contains("Profile beta does not exist") || format!("{absent:#}").contains("Could not open profile beta"), "{absent:#}");
}
