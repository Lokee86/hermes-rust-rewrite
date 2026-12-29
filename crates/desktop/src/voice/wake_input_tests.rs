use super::*;
use crate::interaction_tests::isolated_ui_test;
use std::time::Instant;

#[test]
fn capture_blocks_wake_from_authorization_through_finalization() {
    let mut state = State::default();
    state.preferences.wake_word = true;
    let now = Instant::now();
    for phase in ["idle", "authorizing", "recording", "finishing"] {
        state.authorizing = phase == "authorizing";
        state.recording = phase == "recording";
        state.finishing = phase == "finishing";
        assert_eq!(state.capture_in_progress(), phase != "idle", "{phase}");
        assert_eq!(state.wake_is_blocked(false, now), phase != "idle", "{phase}");
    }
}

fn listening() -> Mercury {
    let (mut app, _) = Mercury::new();
    app.voice.preferences.wake_word = true;
    app.voice.wake_listening = true;
    app.voice.epoch = 42;
    app.voice.transcript = "partial wake input".into();
    app
}

#[test]
fn a_failed_device_stays_off_across_time_chat_switches_and_relaunch() {
    isolated_ui_test(|| {
        let mut app = listening();
        State::save(|p| {
            p.wake_word = true;
            p.locale = "fr".into();
        })
        .unwrap();
        let before = app.composer.text();
        let _ = app.voice_update(Action::Signal(
            42,
            Signal::InputFailure("Device lost".into()),
        ));
        let stopped = app.voice.epoch;
        assert_ne!(stopped, 42);
        assert!(!app.voice.preferences.wake_word && !app.voice.wake_listening);
        assert!(app.voice.wake_retry_after.is_none());
        assert!(
            app.voice
                .wake_failure
                .as_deref()
                .unwrap()
                .contains("Device lost")
        );
        assert_eq!(app.composer.text(), before);
        assert!(app.voice.transcript.is_empty());
        let _ = view(&app);
        let now = Instant::now();
        for delay in [0, 5, 30, 31, 86400] {
            assert!(
                app.voice
                    .wake_is_blocked(false, now + Duration::from_secs(delay))
            );
            let _ = app.voice_update(Action::WakeArm);
            assert_eq!(app.voice.epoch, stopped);
        }
        app.voice.stop_all();
        let _ = app.voice_update(Action::WakeArm);
        assert!(!app.voice.has_active_input() && !app.voice.wake_listening);
        let reopened = State::open();
        assert!(!reopened.preferences.wake_word);
        assert_eq!(reopened.preferences.locale, "fr");
        assert!(reopened.wake_is_blocked(false, now));
    });
}

#[test]
fn retry_accepts_one_current_listener_and_stale_failures_cannot_stop_it() {
    isolated_ui_test(|| {
        let mut app = listening();
        let _ = app.voice_update(Action::Signal(
            42,
            Signal::InputFailure("No microphone".into()),
        ));
        app.running = true; // Keep the real device closed during this settings test.
        let _ = app.voice_update(Action::Wake(true));
        assert!(app.voice.wake_failure.is_none());
        assert!(app.voice.preferences.wake_word && State::open().preferences.wake_word);
        app.running = false;
        assert!(!app.voice.wake_is_blocked(false, Instant::now()));
        #[cfg(not(target_os = "macos"))]
        {
            app.voice.microphone = recorder::SILENT_MICROPHONE;
            let _ = app.voice_update(Action::WakeArm);
            assert!(app.voice.input.is_some());
        }
        #[cfg(target_os = "macos")]
        {
            // Simulate an already-authorized replacement without OS prompts.
            app.voice.wake_listening = true;
            app.voice.recording = true;
        }
        let replacement = app.voice.epoch;
        for late in [
            Signal::InputFailure("old".into()),
            Signal::MicrophonePermission(false),
        ] {
            let _ = app.voice_update(Action::Signal(42, late));
            let _ = app.voice_update(Action::WakeArm);
            assert_eq!(app.voice.epoch, replacement);
            assert!(app.voice.wake_listening);
            assert!(app.voice.wake_failure.is_none());
        }
        let _ = app.voice_update(Action::Wake(false));
        let _ = app.voice_update(Action::Signal(
            replacement,
            Signal::Transcript("Hey Mercury".into(), true),
        ));
        let _ = app.voice_update(Action::WakeArm);
        assert!(!app.voice.conversation && !app.voice.wake_listening);
    });
}

#[test]
fn explicit_stop_or_denial_prevents_delayed_rearming() {
    isolated_ui_test(|| {
        for action in [
            Action::StopRecord,
            Action::CancelRecord,
            Action::Signal(42, Signal::MicrophonePermission(false)),
            Action::Signal(42, Signal::SpeechPermission(false)),
        ] {
            let mut app = listening();
            app.voice.authorizing = true;
            let denied = matches!(&action, Action::Signal(..));
            let _ = app.voice_update(action);
            let _ = app.voice_update(Action::WakeArm);
            assert!(!app.voice.preferences.wake_word && !app.voice.wake_listening);
            assert!(!app.voice.has_active_input() && !app.voice.finishing);
            assert_eq!(app.voice.wake_failure.is_some(), denied);
            assert!(app.voice.epoch != 42);
        }
    });
}

#[test]
fn recognition_errors_and_quiet_endings_can_rearm_but_lose_to_a_manual_stop() {
    isolated_ui_test(|| {
        let mut app = listening();
        let before = Instant::now();
        let _ = app.voice_update(Action::Signal(
            42,
            Signal::Failure("Recognizer busy".into()),
        ));
        let due = app.voice.wake_retry_after.unwrap();
        assert!(app.voice.preferences.wake_word && app.voice.wake_failure.is_none());
        assert!(due >= before + Duration::from_secs(30));
        assert!(
            app.voice
                .wake_is_blocked(false, due - Duration::from_nanos(1))
        );
        assert!(!app.voice.wake_is_blocked(false, due));
        app.voice.wake_listening = true;
        app.voice.wake_retry_after = None;
        app.running = true;
        let _ = app.voice_update(Action::Signal(
            app.voice.epoch,
            Signal::Transcript(String::new(), true),
        ));
        assert!(!app.voice.wake_listening);
        app.running = false;
        assert!(!app.voice.wake_is_blocked(false, due));
        let _ = app.voice_update(Action::Wake(false));
        let _ = app.voice_update(Action::WakeArm);
        assert!(app.voice.wake_is_blocked(false, due));
    });
}

#[test]
fn the_watchdog_only_stops_the_current_listener_and_conversation_stop_is_final() {
    isolated_ui_test(|| {
        let mut app = listening();
        crate::i18n::activate(Some(crate::i18n::Language::Traditional));
        app.voice.recording = true;
        let _ = app.voice_update(Action::CheckInputStream(41));
        assert!(app.voice.wake_listening && app.voice.wake_failure.is_none());
        let _ = app.voice_update(Action::CheckInputStream(42));
        assert!(!app.voice.wake_listening && app.voice.wake_failure.is_some());
        assert_eq!(app.voice.wake_failure.as_deref(), Some("喚醒監聽已停止。麥克風已中斷連線。"));
        crate::i18n::activate(Some(crate::i18n::Language::Simplified));
        app.running = true; // Retry without opening the microphone.
        let _ = app.voice_update(Action::Wake(true));
        assert!(app.voice.preferences.wake_word && app.voice.wake_failure.is_none());
        assert!(app.banner.as_ref().unwrap().text.contains("请说“你好水星”"));
        crate::i18n::activate(None);

        let mut idle = listening();
        idle.voice.recording = false;
        let _ = idle.voice_update(Action::CheckInputStream(42));
        assert!(idle.voice.wake_failure.is_none());

        let mut app = listening();
        app.voice.conversation = true;
        let _ = app.voice_update(Action::Conversation(false));
        assert!(!app.voice.conversation && !app.voice.wake_listening);
        assert!(!app.voice.has_active_input());
    });
}

#[test]
fn input_loss_disables_a_saved_wake_preference_even_during_manual_recording() {
    isolated_ui_test(|| {
        let mut app = listening();
        app.voice.wake_listening = false;
        app.voice.recording = true;
        app.input_failed("Unplugged".into());
        assert!(!app.voice.preferences.wake_word);
        assert!(
            app.voice
                .wake_failure
                .as_deref()
                .unwrap()
                .contains("Unplugged")
        );
        assert!(!State::open().preferences.wake_word);
    });
}

#[tokio::test(start_paused = true)]
async fn watch_ticks_preserve_the_epoch_and_recognition_requires_on_device_support() {
    use iced::futures::StreamExt;
    assert!(wake::check_recognizer(true, true).is_ok());
    assert!(wake::check_recognizer(true, false).is_err());
    assert!(wake::check_recognizer(false, true).is_err());
    let mut tick = iced_runtime::task::into_stream(wake::check_stream(42)).unwrap();
    assert!(matches!(
        tick.next().await,
        Some(iced_runtime::Action::Output(Message::Voice(
            Action::CheckInputStream(42)
        )))
    ));
}

#[test]
fn unsupported_bundle_suppresses_automatic_capture_only_until_reload() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        State::save(|prefs| prefs.wake_word = true).unwrap();
        app.voice = State::open();
        app.voice.dictation_check = || Some("Unavailable in this bundle");
        let epoch = app.voice.epoch;
        let _ = app.voice_update(Action::WakeArm);
        assert_eq!(
            app.voice.wake_failure.as_deref(),
            Some("Unavailable in this bundle")
        );
        app.voice.dictation_check = || panic!("automatic retry after unsupported startup");
        for _ in 0..3 {
            let _ = app.voice_update(Action::WakeArm);
        }
        assert_eq!(app.voice.epoch, epoch);
        assert!(
            !app.voice.has_active_input() && !app.voice.wake_listening && app.voice.input.is_none()
        );
        assert!(State::open().preferences.wake_word);
        app.voice = State::open();
        app.voice.authorizing = true;
        let _ = app.voice_update(Action::Signal(
            app.voice.epoch,
            Signal::MicrophonePermission(false),
        ));
        assert!(!State::open().preferences.wake_word);
    });
}
