use crate::interaction_tests::{click_label, isolated_ui_test};
use crate::*;
use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};
use iced::Color;

const SKILL: &str = "---\nname: release-notes\ndescription: House release notes.\n---\nStart with a one-line summary.";

fn propose(app: &Mercury) -> Store {
    let store = Store::new(app.library.as_ref().unwrap().root());
    store.propose(vec![Operation { name: "release-notes".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: SKILL.into() }] }]).unwrap();
    store
}

fn skills_page() -> Mercury {
    let (mut app, _boot) = Mercury::new();
    app.screen = Screen::Tools;
    app
}

/// Click a control on the Capabilities page and run what it sends.
fn click(app: &mut Mercury, label: &str) {
    for message in click_label(capabilities::view(app), label) { let _ = app.update(message); }
}

fn page_text(app: &Mercury) -> String { crate::interaction_tests::element_texts(capabilities::view(app)).join("\n") }

#[test]
fn refreshing_keeps_the_same_review_open_and_returns_a_replacement_to_the_shelf() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        let root = app.library.as_ref().unwrap().root().to_owned();
        super::refresh(&mut app.capabilities, Some(&root));
        let shown = page_text(&app);
        assert!(shown.contains(SKILL) && shown.lines().any(|line| line == "Approve"), "{shown}");

        let original = store.reviews().unwrap().remove(0);
        store.resolve(&original.id, &original.revision, false).unwrap();
        propose(&app);
        assert_ne!(store.reviews().unwrap()[0].id, original.id);
        super::refresh(&mut app.capabilities, Some(&root));
        let shown = page_text(&app);
        assert!(shown.contains("Waiting for your review") && !shown.lines().any(|line| line == "Approve"), "{shown}");
    });
}

#[test]
fn imported_guide_shows_its_origin_beside_the_exact_review() {
    use mercury_engine::managed_skills::{ProposalOrigin, ProposalSource};
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = Store::new(app.library.as_ref().unwrap().root());
        let proposal = store.propose_from(vec![Operation {
            name: "release-notes".into(), action: SkillAction::Create, expected_revision: None,
            files: vec![FileEdit::Put { path: "SKILL.md".into(), content: SKILL.into() }],
        }], ProposalSource { origin: ProposalOrigin::ProfileImport, session_id: None }).unwrap();
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        let shown = page_text(&app);
        assert!(shown.contains("Profile import · release-notes") && shown.contains(SKILL));
        click(&mut app, "Approve");
        assert_eq!(store.review(&proposal.id).unwrap().status, mercury_engine::managed_skills::ReviewStatus::Approved);
        assert_eq!(store.list(false).unwrap()[0].origin, "profile_import");
    });
}

#[test]
fn a_new_window_distinguishes_a_refinement_from_the_skills_original_source() {
    use mercury_engine::managed_skills::{ProposalOrigin, ProposalSource};
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = Store::new(app.library.as_ref().unwrap().root());
        let propose = |action, expected_revision, content: &str, origin| {
            store
                .propose_from(
                    vec![Operation {
                        name: "release-notes".into(),
                        action,
                        expected_revision,
                        files: vec![FileEdit::Put {
                            path: "SKILL.md".into(),
                            content: content.into(),
                        }],
                    }],
                    ProposalSource {
                        origin,
                        session_id: None,
                    },
                )
                .unwrap()
        };
        propose(SkillAction::Create, None, SKILL, ProposalOrigin::UserTaught);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        assert!(page_text(&app).contains("/learn · release-notes"));
        click(&mut app, "Approve");

        let edited = format!("{SKILL}\nInclude the migration steps.");
        let proposal = propose(SkillAction::Edit, Some(1), &edited, ProposalOrigin::Refined);
        let mut reviewer = skills_page();
        let _ = capabilities::open(&mut reviewer);
        click(&mut reviewer, "Review");
        let shown = page_text(&reviewer);
        assert!(shown.contains("/refine · release-notes"), "{shown}");
        assert!(shown.contains(&format!("Before\n{SKILL}")));
        assert!(shown.contains(&format!("After\n{edited}")));
        assert_eq!(
            store.read_snapshot("release-notes").unwrap().skill.revision,
            1
        );
        click(&mut reviewer, "Approve");
        let saved = store.read_snapshot("release-notes").unwrap();
        assert_eq!(saved.skill.revision, 2);
        assert_eq!(saved.skill.origin, "user_taught");
        assert_eq!(saved.files["SKILL.md"], edited);
        let mut review = store.review(&proposal.id).unwrap();
        assert_eq!(review.origin, Some(ProposalOrigin::Refined));
        use crate::i18n::{Language, activate};
        for (language, agent, imported, consolidation) in [
            (
                Language::English,
                "Agent proposal",
                "Profile import",
                "Skill consolidation",
            ),
            (Language::Simplified, "智能体提案", "配置导入", "技能合并"),
            (Language::Traditional, "代理提案", "設定檔匯入", "技能合併"),
        ] {
            activate(Some(language));
            for (origin, label) in [
                (ProposalOrigin::AgentAuthored, agent),
                (ProposalOrigin::ProfileImport, imported),
                (ProposalOrigin::Consolidation, consolidation),
                (ProposalOrigin::UserTaught, "/learn"),
                (ProposalOrigin::Refined, "/refine"),
            ] {
                review.origin = Some(origin);
                assert_eq!(
                    super::proposal_title(&review),
                    format!("{label} · release-notes")
                );
            }
            review.origin = None;
            assert_eq!(super::proposal_title(&review), "release-notes");
        }
        activate(None);
    });
}

#[test]
fn review_shelf_keeps_the_tint_subtle_and_the_action_readable() {
    for dark in [false, true] {
        let accent = ui::palette(dark).accent;
        let panel = super::shelf_panel(accent);
        assert_eq!(panel.background, Some(Color { a: 0.06, ..accent }.into()));
        assert_eq!(panel.border.color, Color { a: 0.3, ..accent });
        for (status, alpha) in [(iced::widget::button::Status::Active, 1.0), (iced::widget::button::Status::Hovered, 0.85)] {
            let style = super::review_button(accent, status);
            assert_eq!(style.background, Some(Color { a: alpha, ..accent }.into()));
            assert_eq!(style.text_color, Color::WHITE);
            assert_eq!(style.border.radius, 6.0.into());
        }
    }
}

#[test]
fn a_proposed_skill_is_read_and_approved_on_the_skills_page() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        assert!(page_text(&app).contains("Waiting for your review"));

        click(&mut app, "Review");
        let shown = page_text(&app);
        assert!(shown.contains("New skill") && shown.contains(SKILL), "the whole proposed file is shown before approval:\n{shown}");
        assert!(store.list(false).unwrap().is_empty(), "opening a proposal does not activate it");

        click(&mut app, "Approve");
        assert!(store.reviews().unwrap().is_empty());
        assert_eq!(store.list(false).unwrap().len(), 1, "the approved skill is active");
        let after = page_text(&app);
        assert!(after.contains("Approved release-notes") && !after.contains("Waiting for your review"), "{after}");
    });
}

#[test]
fn a_rejected_proposal_changes_nothing() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        click(&mut app, "Reject");
        assert!(store.reviews().unwrap().is_empty());
        assert!(store.list(false).unwrap().is_empty());
    });
}

#[test]
fn reviews_show_edits_archiving_and_restoring_an_existing_skill() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        click(&mut app, "Approve");

        let edited = format!("{SKILL}\nEnd with a compatibility note.");
        for (action, label, archived) in [
            (SkillAction::Edit, "Update", false),
            (SkillAction::Archive, "Archive", true),
            (SkillAction::Restore, "Restore", false),
        ] {
            let current = store.list(true).unwrap().remove(0);
            let files = if matches!(action, SkillAction::Edit) {
                vec![FileEdit::Put { path: "SKILL.md".into(), content: edited.clone() }]
            } else {
                vec![]
            };
            store.propose(vec![Operation {
                name: current.name, action, expected_revision: Some(current.revision), files,
            }]).unwrap();
            let _ = capabilities::open(&mut app);
            click(&mut app, "Review");
            let shown = page_text(&app);
            assert!(shown.lines().any(|line| line == label), "{shown}");
            if label == "Update" {
                assert!(shown.contains(&format!("Before\n{SKILL}")) && shown.contains(&format!("After\n{edited}")), "{shown}");
            }
            click(&mut app, "Approve");
            let settled = store.list(true).unwrap().remove(0);
            assert_eq!(settled.archived, archived);
            assert!(settled.revision > current.revision);
        }
    });
}

#[test]
fn a_proposal_settled_elsewhere_is_not_approved_again() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        // The gateway command line settles it while the page is open.
        let pending = store.reviews().unwrap().remove(0);
        store.resolve(&pending.id, &pending.revision, false).unwrap();

        click(&mut app, "Approve");
        assert!(store.list(false).unwrap().is_empty(), "a rejected proposal stays rejected");
        let shown = page_text(&app);
        assert!(shown.contains("Could not approve release-notes") && !shown.contains("Waiting for your review"), "{shown}");
    });
}

#[test]
fn skills_command_opens_skills_while_tools_keeps_the_selected_tab() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        propose(&app);
        for page in [capabilities::Page::Plugins, capabilities::Page::Connectors] {
            let _ = app.update(Message::Capability(capabilities::Action::Show(page)));
            let _ = app.update(Message::Navigate(Screen::Chat));
            assert!(app.screen == Screen::Chat);
            let _ = slash::run(&mut app, "/tools").unwrap();
            assert!(app.screen == Screen::Tools);
            assert!(app.capabilities.page == page);
            assert!(!page_text(&app).contains("Waiting for your review"));
            let _ = slash::run(&mut app, "/skills").unwrap();
            assert!(page_text(&app).contains("Waiting for your review"));
        }
    });
}

#[test]
fn a_proposal_settled_before_opening_has_no_review_actions() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        let pending = store.reviews().unwrap().remove(0);
        store.resolve(&pending.id, &pending.revision, false).unwrap();

        click(&mut app, "Review");
        let shown = page_text(&app);
        assert!(shown.contains("already settled") && !shown.contains("Waiting for your review"), "{shown}");
        assert!(!shown.contains("Approve") && !shown.contains("Reject"));
    });
}

#[test]
fn an_approval_from_a_closed_review_is_ignored() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        let actions = click_label(capabilities::view(&app), "Approve");
        assert_eq!(actions.len(), 1);
        click(&mut app, "Skills");
        for message in actions { let _ = app.update(message); }
        assert_eq!(store.reviews().unwrap().len(), 1);
    });
}

#[test]
fn leaving_skills_for_chat_ignores_an_approval_from_the_previous_view() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        let actions = click_label(capabilities::view(&app), "Approve");
        assert_eq!(actions.len(), 1);

        let _ = app.update(Message::Navigate(Screen::Chat));
        for message in actions { let _ = app.update(message); }
        assert!(app.screen == Screen::Chat);
        assert_eq!(store.reviews().unwrap().len(), 1);
        assert!(store.list(false).unwrap().is_empty());
        let _ = app.update(Message::Navigate(Screen::Tools));
        assert!(page_text(&app).contains("Waiting for your review"));
    });
}

#[test]
fn a_remote_view_and_other_profile_do_not_show_local_review_choices() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        let actions = click_label(capabilities::view(&app), "Approve");
        assert_eq!(actions.len(), 1);

        app.connections.config.mode = connections::Mode::Remote;
        assert!(!page_text(&app).contains("Approve"));
        for message in actions.clone() { let _ = app.update(message); }
        assert_eq!(store.reviews().unwrap().len(), 1);

        app.connections.config.mode = connections::Mode::Local;
        let profile = app.library.as_ref().unwrap().create_profile("writing").unwrap();
        app.library = Some(mercury_library::Library::open(&profile.path).unwrap());
        assert!(!page_text(&app).contains("Approve"));
        for message in actions { let _ = app.update(message); }
        assert_eq!(store.reviews().unwrap().len(), 1);
    });
}

#[test]
fn review_actions_only_work_on_the_skills_list() {
    isolated_ui_test(|| {
        let open = |app: &mut Mercury| {
            let id = Store::new(app.library.as_ref().unwrap().root()).reviews().unwrap().remove(0).id;
            let _ = app.update(Message::Capability(capabilities::Action::Review(super::Action::Open(id))));
            super::is_open(app)
        };
        let mut app = skills_page();
        propose(&app);
        let _ = capabilities::open(&mut app);
        for page in [capabilities::Page::Plugins, capabilities::Page::Connectors] {
            let _ = app.update(Message::Capability(capabilities::Action::Show(page)));
            assert!(!open(&mut app));
        }
        let _ = app.update(Message::Capability(capabilities::Action::Show(capabilities::Page::Skills)));
        app.screen = Screen::Chat;
        assert!(!open(&mut app), "the Skills page is not on screen");
        app.screen = Screen::Tools;
        app.capabilities.detail = Some("a catalog skill".into());
        assert!(!open(&mut app), "a catalog skill's page is open");
        app.capabilities.detail = None;
        assert!(open(&mut app));
    });
}

#[test]
fn a_review_whose_revision_moved_on_is_closed_and_cannot_be_approved() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        let store = propose(&app);
        let _ = capabilities::open(&mut app);
        click(&mut app, "Review");
        let pending = store.reviews().unwrap().remove(0);
        let resolve = super::Action::Resolve { id: pending.id.clone(), revision: "an older revision".into(), approve: true };
        let _ = app.update(Message::Capability(capabilities::Action::Review(resolve)));
        assert_eq!(store.reviews().unwrap().len(), 1, "only the revision on screen can be approved");
        assert!(store.list(false).unwrap().is_empty());
        assert!(!page_text(&app).contains("Could not"), "a stale click is ignored, not reported as a failed approval");

        app.capabilities.review.open.as_mut().unwrap().revision = "an older revision".into();
        let root = app.library.as_ref().unwrap().root().to_owned();
        super::refresh(&mut app.capabilities, Some(&root));
        assert!(!super::is_open(&app), "the proposal on screen is no longer the pending one");
    });
}

#[test]
fn page_commands_next_to_skills_still_open_their_pages() {
    isolated_ui_test(|| {
        let mut app = skills_page();
        for (command, screen) in [("/tools", Screen::Tools), ("/agents", Screen::Agents), ("/tasks", Screen::Agents)] {
            app.screen = Screen::Chat;
            let _ = slash::run(&mut app, command).unwrap();
            assert!(app.screen == screen, "{command}");
        }
    });
}
