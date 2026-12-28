use super::*;

const OTHER: &str = "MERCURY_TEST_SECOND_WINDOW";

async fn check_second_window(expected: PathBuf) {
    assert_eq!(
        PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap()),
        expected
    );
    let (_gateway, _owner) = start_local_profile(Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "second-model".into(),
        api_key: String::new(),
        ..Default::default()
    })
    .await;
    let mut second = Window::new();
    second.until(|app| app.chat.ready).await;
    let library = second.app.library.as_ref().unwrap();
    assert_eq!(library.root(), expected);
    assert_eq!(library.current_profile().name, "second");
    assert_eq!(second.app.config.model, "second-model");
    assert!(second.app.onboarding.open);
    second.dispatch(Message::Onboarding(onboarding::Action::Close));
    assert!(second.app.composer.text().is_empty());
    assert!(second.app.draft_files.files.is_empty());
    assert_eq!(second.app.draft_files.pending, 0);
    assert!(second.app.approvals.is_empty());
    assert!(second.app.history.turns.is_empty());
    assert!(!second.app.running);
    second.dispatch(Message::Close);
}

async fn open_second_window(first: &mut Window) {
    let library = first.app.library.clone().unwrap();
    let other = library.create_profile("second").unwrap();
    first.dispatch(Message::Navigate(Screen::Profiles));
    first.dispatch(Message::Profile(profiles::Action::Select(
        other.name.clone(),
    )));
    let selected = click_label(profiles::portal_stage(&first.app), "Open in its window")
        .into_iter()
        .find_map(|message| match message {
            Message::Profile(profiles::Action::Open(name)) => Some(name),
            _ => None,
        })
        .expect("the profile button must open the selected profile");
    assert_eq!(selected, other.name);
    let path = library.profile_path(&selected).unwrap();
    let current = std::thread::current();
    let name = current.name().unwrap();
    // Use the profile switcher's executable and environment. Re-enter only this
    // test in the child, so the second window runs without a display.
    let mut command = tokio::process::Command::from(profiles::window_command(&path).unwrap());
    command
        .args(["--exact", name, "--nocapture"])
        .env(OTHER, other.path)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("second profile window timed out")
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed"),
        "second window failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    first.dispatch(Message::Navigate(Screen::Chat));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_profile_window_leaves_draft_files_and_approval_with_the_first_chat() {
    if !in_isolated_profile() {
        return;
    }
    if let Some(second) = std::env::var_os(OTHER) {
        return check_second_window(second.into()).await;
    }
    let root = test_root();
    let (config, provider) = isolation::clock_provider(&root).await;
    let (_gateway, _owner) = start_local_profile(config).await;
    let mut first = Window::new();
    first.until(|app| app.chat.ready).await;
    assert!(first.app.onboarding.open);
    first.dispatch(Message::Onboarding(onboarding::Action::Next));
    first.dispatch(Message::Onboarding(onboarding::Action::Close));
    assert!(onboarding::completed(&first.app));
    first.app.models.catalog = vec![mercury_engine::models::Model {
        id: "selected-model".into(),
        ..Default::default()
    }];
    first.dispatch(Message::Models(models::Action::Open));
    first.dispatch(Message::Models(models::Action::Select(
        "selected-model".into(),
        None,
    )));
    assert_eq!(Preferences::load().model, "selected-model");
    first.send("clock");
    first.until(|app| !app.approvals.is_empty()).await;
    let approval = &first.app.approvals[0];
    let (id, generation) = (approval.call.id.clone(), approval.generation);
    assert_ne!(id, "clock", "the approval and tool call use separate IDs");
    first.dispatch(Message::Edit(text_editor::Action::Edit(
        text_editor::Edit::Paste(std::sync::Arc::new("Next question".into())),
    )));
    let input = root.join("notes.txt");
    std::fs::write(&input, "For the next turn").unwrap();
    first.dispatch(Message::Attachment(attachments::Action::Drop(input)));
    first.until(|app| app.draft_files.pending == 0).await;
    assert_eq!(first.app.draft_files.files.len(), 1);
    let attachment = first.app.draft_files.files[0].clone();
    assert_eq!(attachment.name, "notes.txt");
    first.app.save_draft().unwrap();
    assert_eq!(first.app.composer.text(), "Next question");

    open_second_window(&mut first).await;
    assert_eq!(first.app.composer.text(), "Next question");
    assert_eq!(
        first.app.draft_files.files.as_slice(),
        std::slice::from_ref(&attachment)
    );
    assert_eq!(first.app.approvals.len(), 1);
    assert_eq!(first.app.approvals[0].call.id, id);
    assert_eq!(first.app.approvals[0].generation, generation);
    first.dispatch(Message::Approve(id, generation, true));
    first
        .until(|app| !app.running && app.approvals.is_empty())
        .await;
    assert_eq!(first.app.history.turns.len(), 1);
    let turn = &first.app.history.turns[0];
    assert_eq!(turn.model, "selected-model");
    assert!(turn.attachments.is_empty());
    assert_eq!(turn.status, mercury_engine::Status::Complete);
    let calls: Vec<_> = turn
        .entries
        .iter()
        .filter_map(|entry| match entry {
            Entry::Tool {
                id, name, approved, ..
            } => Some((id.as_str(), name.as_str(), *approved)),
            _ => None,
        })
        .collect();
    // History records the provider's tool call ID. The gateway issues its own approval ID.
    assert_eq!(calls, [("clock", "get_current_time", true)]);
    assert_eq!(first.app.composer.text(), "Next question");
    assert_eq!(first.app.draft_files.files, [attachment]);
    first.dispatch(Message::Close);
    provider.abort();
}
