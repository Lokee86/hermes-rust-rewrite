use super::*;
use crate::interaction_tests::{Window, click_label, in_isolated_profile, start_local_profile};
use crate::{Message, Screen};

fn link(scheduled: &Scheduled, label: &str) -> Message {
    let detail = scheduled.inbox_stage_body(true).map(Message::Scheduled);
    let mut clicks = click_label(detail, label);
    assert_eq!(clicks.len(), 1);
    clicks.pop().unwrap()
}

#[tokio::test]
async fn inbox_links_follow_only_the_selected_result_and_profile() {
    if !in_isolated_profile() {
        return;
    }
    let config = mercury_engine::Config {
        model: "inbox".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let root = std::path::PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
    let library = mercury_library::Library::open(root).unwrap();
    let result = library.create_session(None, Some("Result")).unwrap();
    let source = library.create_session(None, Some("Routine")).unwrap();
    let store = Store::open_gateway(library.root()).unwrap();
    let now = Utc::now();
    let job = store
        .create(
            Draft {
                name: "Morning".into(),
                prompt: "report".into(),
                deliver: "inbox".into(),
                paused: true,
                ..Draft::default()
            },
            now,
        )
        .unwrap();
    let claim = store.claim_gateway_now(&job.id, "test", now).unwrap();
    store
        .bind_gateway_session(&claim.run.id, &result.id)
        .unwrap();
    store
        .bind_gateway_routine(&claim.run.id, &source.id)
        .unwrap();
    store.begin(&claim, now).unwrap();
    let item = store
        .finish_gateway_inbox(&claim, "report".into(), now)
        .unwrap();
    drop(store);
    let initial = library.create_session(None, Some("Start")).unwrap().id;
    library.select_session(&initial).unwrap();
    let (_gateway, _owner) = start_local_profile(config).await;
    let mut window = Window::new();
    window
        .until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id == initial))
        .await;
    window.app.screen = Screen::Cron;
    let scheduled = &mut window.app.scheduled;
    scheduled.jobs = vec![job.clone()];
    scheduled.inbox = vec![item.clone()];
    scheduled.inbox_open = true;
    scheduled.inbox_selected = Some(item.id.clone());
    let scope = scheduled.scope;
    let stale = Action::InboxSelect(scope + 1, item.id.clone());
    scheduled.inbox_selected = None;
    let _ = scheduled.inbox_action(&stale);
    assert!(scheduled.inbox_selected.is_none());
    scheduled.inbox_selected = Some(item.id.clone());
    let run = link(scheduled, "Show run");
    let chat = link(scheduled, "Open result chat");
    let routine = link(scheduled, "Routine chat");
    assert!(!scheduled.inbox_chat(scope, &item.id, &initial));
    assert!(scheduled.inbox_chat(scope, &item.id, &result.id));
    assert!(scheduled.inbox_chat(scope, &item.id, &source.id));

    for (open, selected, revision) in [
        (false, true, scope),
        (true, false, scope),
        (true, true, scope + 1),
    ] {
        let state = &mut window.app.scheduled;
        state.inbox_open = open;
        state.inbox_selected = selected.then(|| item.id.clone());
        state.scope = revision;
        for click in [&chat, &routine, &run] {
            window.dispatch(click.clone());
        }
        assert_eq!(window.app.current.as_ref().unwrap().id, initial);
        assert_eq!(window.app.screen, Screen::Cron);
        assert!(window.app.scheduled.shown_run.is_none());
    }

    window.app.scheduled.scope = scope;
    window.app.screen = Screen::Chat;
    window.dispatch(run.clone());
    assert!(window.app.scheduled.shown_run.is_none());
    window.dispatch(chat.clone());
    assert_eq!(window.app.current.as_ref().unwrap().id, initial);
    window.app.screen = Screen::Cron;
    window.dispatch(chat);
    window
        .until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id == result.id))
        .await;
    window.app.screen = Screen::Cron;
    window.dispatch(routine);
    window
        .until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id == source.id))
        .await;
    window.app.screen = Screen::Cron;
    window.dispatch(run);
    assert_eq!(window.app.scheduled.selected, Some(job.id));
    assert_eq!(window.app.scheduled.shown_run, Some(claim.run.id));
}

fn inbox_scheduled(root: &std::path::Path) -> Scheduled {
    let mut scheduled = Scheduled::new();
    scheduled.profile = Some(root.to_owned());
    scheduled.store = Some(Store::open_view(root).unwrap());
    scheduled
}

fn deliver_brief(store: &Store, now: chrono::DateTime<Utc>) -> cron::Claim {
    let job = store
        .create(
            Draft {
                name: "Morning brief".into(),
                prompt: "summarize".into(),
                deliver: "inbox".into(),
                paused: true,
                ..Draft::default()
            },
            now,
        )
        .unwrap();
    let claim = store.claim_gateway_now(&job.id, "inbox-run", now).unwrap();
    store
        .bind_gateway_session(&claim.run.id, "run-chat")
        .unwrap();
    store
        .bind_gateway_routine(&claim.run.id, "routine-chat")
        .unwrap();
    store.begin(&claim, now).unwrap();
    store
        .finish_gateway_inbox(&claim, "the brief".into(), now)
        .unwrap();
    claim
}

#[tokio::test]
async fn stale_inbox_selections_never_mark_a_result_read() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_gateway(directory.path()).unwrap();
    deliver_brief(&store, Utc::now());
    let mut scheduled = inbox_scheduled(directory.path());
    refresh(&mut scheduled).await;
    let id = scheduled.inbox[0].id.clone();
    let scope = scheduled.scope;

    for (open, revision, row) in [
        (false, scope, id.as_str()),
        (true, scope, "removed"),
        (true, scope + 1, id.as_str()),
    ] {
        let _ = scheduled.update(Action::InboxView(open), config());
        let task = scheduled.update(Action::InboxSelect(revision, row.into()), config());
        assert!(scheduled.inbox_selected.is_none(), "stale selection {row}");
        assert!(iced_runtime::task::into_stream(task).is_none());
        assert!(store.inbox_items(1).unwrap().0[0].unread);
    }
}

#[tokio::test]
async fn inbox_lists_delivered_results_and_opens_their_run_and_routine_chats() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_gateway(directory.path()).unwrap();
    let now = Utc::now();
    let cron::Claim { job, run } = deliver_brief(&store, now);
    let item = store.inbox_items(10).unwrap().0.remove(0);
    let texts = |element: Element<'_, Action>| {
        crate::interaction_tests::element_texts(element.map(crate::Message::Scheduled))
    };
    let mut scheduled = inbox_scheduled(directory.path());
    refresh(&mut scheduled).await;
    assert!(
        scheduled.inbox.len() == 1
            && scheduled.inbox_unread == 1
            && scheduled.unread_badge().as_deref() == Some("1")
            && !scheduled.inbox_open
    );
    let _ = scheduled.update(Action::InboxView(true), config());
    let rows = texts(scheduled.portal_list(true));
    assert!(
        scheduled.inbox_open
            && rows.iter().any(|l| l == "Morning brief")
            && rows.iter().any(|l| l == "the brief"),
        "{rows:?}"
    );
    assert!(
        texts(scheduled.portal_stage(true))
            .iter()
            .any(|l| l == "Pick a result")
    );
    let select = Action::InboxSelect(scheduled.scope, item.id.clone());
    apply(&mut scheduled, select).await;
    refresh(&mut scheduled).await;
    assert!(
        scheduled.inbox_open
            && scheduled.inbox_selected.as_deref() == Some(item.id.as_str())
            && scheduled.inbox_unread == 0
            && !store.inbox_items(10).unwrap().0[0].unread
    );
    let follow = Action::InboxRun(scheduled.scope, item.id.clone());
    let detail = texts(scheduled.inbox_stage_body(true));
    for expected in [
        "Morning brief",
        "the brief",
        "Open result chat",
        "Routine chat",
        "Show run",
    ] {
        assert!(
            detail.iter().any(|l| l == expected),
            "{expected}: {detail:?}"
        );
    }
    let _ = scheduled.update(
        Action::InboxRun(scheduled.scope, "missing".into()),
        config(),
    );
    assert!(
        scheduled.inbox_open,
        "an unknown routine leaves the Inbox open"
    );
    scheduled.templates = true;
    scheduled.template = Some((0, BTreeMap::new()));
    scheduled.template_query = "stale".into();
    apply(&mut scheduled, follow.clone()).await;
    assert!(
        !scheduled.inbox_open
            && scheduled.selected.as_deref() == Some(job.id.as_str())
            && scheduled.shown_run.as_deref() == Some(run.id.as_str())
    );
    assert!(
        !scheduled.templates && scheduled.template.is_none() && scheduled.template_query.is_empty(),
        "following a run drops a stale template overlay"
    );
    let _ = scheduled.update(Action::InboxView(true), config());
    let select = Action::InboxSelect(scheduled.scope, item.id.clone());
    apply(&mut scheduled, select).await;
    let _ = scheduled.update(Action::InboxView(false), config());
    assert!(
        !scheduled.inbox_open && scheduled.inbox_selected.is_none(),
        "closing the page drops the open item"
    );
    store.set_inbox_read(&item.id, true, now).unwrap();
    scheduled.inbox_selected = Some("gone".into());
    refresh(&mut scheduled).await;
    assert!(scheduled.inbox_selected.is_none() && scheduled.unread_badge().is_none());

    // The page says what it is showing: an empty Inbox, the loaded state, its header and the New-routine tab switch.
    let blank = tempfile::tempdir().unwrap();
    let mut empty = inbox_scheduled(blank.path());
    refresh(&mut empty).await;
    let _ = empty.update(Action::InboxView(true), config());
    let none = texts(empty.inbox_stage_body(true));
    assert!(
        none.iter().any(|l| l == "No results yet")
            && none
                .iter()
                .any(|l| l.contains("deliver to the profile Inbox")),
        "{none:?}"
    );
    scheduled.inbox_selected = None;
    scheduled.loading = true;
    assert!(
        texts(scheduled.inbox_stage_body(true))
            .iter()
            .any(|l| l == "Pick a result"),
        "a loaded page does not read as loading"
    );
    scheduled.loading = false;
    scheduled.selected = Some(job.id.clone());
    let _ = scheduled.update(Action::InboxView(true), config());
    let stage = texts(scheduled.portal_stage(true));
    assert_eq!(
        stage.iter().filter(|l| *l == "Inbox").count(),
        2,
        "the Inbox header and its tab name it: {stage:?}"
    );
    assert!(
        stage.iter().any(|l| l.contains("1 result ·")),
        "the heading counts Inbox results: {stage:?}"
    );
    let _ = scheduled.update(Action::New, config());
    assert!(
        !scheduled.inbox_open && scheduled.templates,
        "New routine leaves the Inbox for the template picker"
    );
    let _ = scheduled.update(Action::TemplatesClose, config());
    let closed = texts(scheduled.portal_stage(true));
    assert!(
        closed.iter().any(|l| l == "Morning brief"),
        "a selected routine keeps its detail header: {closed:?}"
    );

    // Another routine's delete confirmation or unsaved edit owns the stage: following a result must not replace it.
    let evening = store
        .create(
            Draft {
                name: "Evening digest".into(),
                prompt: "digest".into(),
                paused: true,
                ..Draft::default()
            },
            now,
        )
        .unwrap();
    refresh(&mut scheduled).await;
    scheduled.selected = Some(evening.id.clone());
    let _ = scheduled.update(Action::Delete(evening.id.clone()), config());
    let _ = scheduled.update(Action::InboxView(true), config());
    let select = Action::InboxSelect(scheduled.scope, item.id.clone());
    apply(&mut scheduled, select).await;
    assert!(
        !texts(scheduled.inbox_stage_body(true))
            .iter()
            .any(|l| l == "Show run"),
        "follow is withheld while a delete confirmation is open"
    );
    let _ = scheduled.update(follow.clone(), config());
    assert!(
        scheduled.inbox_open && scheduled.delete.as_deref() == Some(evening.id.as_str()),
        "a delete confirmation blocks following a run"
    );
    let _ = scheduled.update(Action::DeleteCancel, config());
    apply(&mut scheduled, follow.clone()).await;
    let shown = texts(scheduled.portal_stage(true));
    assert!(
        shown.iter().any(|l| l == "Morning brief") && !shown.iter().any(|l| l == "Delete routine?"),
        "the detail matches the header after the confirmation closes: {shown:?}"
    );
    let _ = scheduled.update(Action::InboxView(true), config());
    let select = Action::InboxSelect(scheduled.scope, item.id.clone());
    apply(&mut scheduled, select).await;
    let _ = scheduled.update(Action::Edit(evening.id.clone()), config());
    scheduled.editor.as_mut().unwrap().prompt =
        text_editor::Content::with_text("unsaved evening edit");
    let _ = scheduled.update(follow.clone(), config());
    assert!(
        scheduled.inbox_open
            && scheduled.editor.as_ref().unwrap().prompt.text() == "unsaved evening edit",
        "an open editor blocks following a run and keeps its draft"
    );
    assert!(
        !texts(scheduled.inbox_stage_body(true))
            .iter()
            .any(|l| l == "Show run"),
        "follow is withheld while an edit is open"
    );
    let _ = scheduled.update(Action::EditorClose, config());
    apply(&mut scheduled, follow.clone()).await;
    let shown = texts(scheduled.portal_stage(true));
    assert!(
        shown.iter().any(|l| l == "Morning brief")
            && !shown.iter().any(|l| l.contains("Evening digest")),
        "the detail follows the result once the editor closes: {shown:?}"
    );
}

#[tokio::test]
async fn inbox_loads_older_pages_and_keeps_a_result_beyond_the_first_page_across_refresh() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open_gateway(directory.path()).unwrap();
    let now = Utc::now();
    let job = store
        .create(
            Draft {
                name: "Digest".into(),
                prompt: "summarize".into(),
                deliver: "inbox".into(),
                paused: true,
                ..Draft::default()
            },
            now,
        )
        .unwrap();
    for i in 0..51i64 {
        let at = now + chrono::Duration::seconds(i);
        let claim = store
            .claim_gateway_now(&job.id, &format!("digest-{i:02}"), at)
            .unwrap();
        store.begin(&claim, at).unwrap();
        store
            .finish_gateway_inbox(&claim, format!("output {i:02}"), at)
            .unwrap();
    }
    let texts = |element: Element<'_, Action>| {
        crate::interaction_tests::element_texts(element.map(crate::Message::Scheduled))
    };
    let mut scheduled = inbox_scheduled(directory.path());
    refresh(&mut scheduled).await;
    assert_eq!(
        (
            scheduled.inbox.len(),
            scheduled.inbox_total,
            scheduled.inbox_next
        ),
        (50, 51, Some(50)),
        "the first page names the next one"
    );
    for item in store.inbox_items(51).unwrap().0.iter().take(50) {
        store.set_inbox_read(&item.id, true, now).unwrap();
    }
    refresh(&mut scheduled).await;
    assert_eq!(
        (
            scheduled.inbox.len(),
            scheduled.inbox_unread,
            scheduled.unread_badge().as_deref()
        ),
        (50, 1, Some("1")),
        "the unread result sits beyond the first page"
    );
    let _ = scheduled.update(Action::InboxView(true), config());
    assert!(
        texts(scheduled.portal_list(true))
            .iter()
            .any(|l| l == "Load older results")
    );
    apply(&mut scheduled, Action::InboxMore).await;
    refresh(&mut scheduled).await;
    assert_eq!(
        (
            scheduled.inbox.len(),
            scheduled.inbox_total,
            scheduled.inbox_next
        ),
        (51, 51, None),
        "the older page arrives"
    );
    assert!(
        !texts(scheduled.portal_list(true))
            .iter()
            .any(|l| l == "Load older results")
    );
    let oldest = scheduled.inbox.last().unwrap().clone();
    assert!(
        oldest.output == "output 00" && oldest.unread,
        "the oldest result is the one that was hidden"
    );
    assert!(
        texts(scheduled.portal_stage(true))
            .iter()
            .any(|l| l.contains("51 results ·")),
        "the heading counts Inbox results, not routines"
    );
    let select = Action::InboxSelect(scheduled.scope, oldest.id.clone());
    apply(&mut scheduled, select).await;
    refresh(&mut scheduled).await;
    assert!(
        scheduled.inbox_selected.as_deref() == Some(oldest.id.as_str())
            && scheduled.inbox_unread == 0
    );
    assert!(
        !store
            .inbox_items(60)
            .unwrap()
            .0
            .iter()
            .find(|i| i.id == oldest.id)
            .unwrap()
            .unread,
        "reading the older result persists"
    );
    assert!(
        texts(scheduled.inbox_stage_body(true))
            .iter()
            .any(|l| l == "output 00"),
        "the older result stays open after refreshing"
    );
    assert_eq!(
        scheduled.inbox.len(),
        51,
        "a refresh keeps the loaded window"
    );

    // Another window delivers a result while row 50 is open on the first page.
    let mut first = inbox_scheduled(directory.path());
    refresh(&mut first).await;
    let _ = first.update(Action::InboxView(true), config());
    let row = first.inbox.last().unwrap().clone();
    let select = Action::InboxSelect(first.scope, row.id.clone());
    apply(&mut first, select).await;
    let at = now + chrono::Duration::seconds(51);
    let claim = store.claim_gateway_now(&job.id, "digest-51", at).unwrap();
    store.begin(&claim, at).unwrap();
    store.finish_gateway_inbox(&claim, "new delivery".into(), at).unwrap();
    refresh(&mut first).await;
    assert_eq!(first.inbox[0].output, "new delivery");
    assert_eq!((first.inbox_total, first.inbox_unread, first.inbox_next), (52, 1, Some(51)));
    assert_eq!(first.inbox_selected.as_deref(), Some(row.id.as_str()));
    assert!(texts(first.inbox_stage_body(true)).contains(&row.output));
    // Only a deliberate "Load older" expands the window beyond this selection.
    let mut pruned = store.inbox_snapshot().unwrap();
    pruned.items.retain(|item| item.id != row.id);
    pruned.total_count -= 1;
    first.show_inbox(pruned);
    assert!(first.inbox_selected.is_none());
    assert_eq!(first.inbox_next, Some(50));
    first.inbox_selected = Some(row.id.clone());
    refresh(&mut first).await;
    apply(&mut first, Action::InboxMore).await;
    assert_eq!(first.inbox_wanted, 51 + cron::INBOX_LIST_LIMIT);
    assert_eq!((first.inbox.len(), first.inbox_next), (52, None));
    assert_eq!(first.inbox.last().unwrap().id, oldest.id);
    let follow = Action::InboxRun(first.scope, row.id);
    apply(&mut first, follow).await;
    assert_eq!(first.shown_run.as_deref(), Some(row.run_id.as_str()));
}
