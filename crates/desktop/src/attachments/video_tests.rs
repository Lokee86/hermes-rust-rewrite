use super::*;
use crate::{interaction_tests::isolated_ui_test, models};
use mercury_engine::models::Model;

fn chat(vision: Option<bool>) -> Mercury {
    let (mut app, _) = Mercury::new();
    let summary = app
        .library
        .as_ref()
        .unwrap()
        .create_session(None, Some("clip"))
        .unwrap();
    app.open_gateway_chat(summary);
    app.chat.ready = true;
    app.chat.tasks.clear();
    app.config = mercury_engine::Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        ..Default::default()
    };
    app.models = models::State::default();
    let request = app.catalog_request();
    let model = Model {
        id: app.config.model.clone(),
        supports_vision: vision,
        ..Default::default()
    };
    let _ = app.update(Message::Models(models::Action::Loaded(
        request,
        Ok((app.config.base_url.clone(), vec![model])),
    )));
    app.banner = None;
    app
}

#[test]
fn mp4_requires_confirmed_local_vision_before_starting_work() {
    isolated_ui_test(|| {
        for vision in [None, Some(false), Some(true)] {
            let mut app = chat(vision);
            if vision == Some(true) {
                app.connections.config.mode = connections::Mode::Remote;
            }
            let work = app.attachment_action(Action::Drop("unused.MP4".into()));
            assert_eq!(work.units(), 0);
            assert_eq!(app.draft_files.pending, 0);
            assert!(app.draft_files.video.is_none() && app.draft_files.files.is_empty());
            assert!(app.banner.as_ref().is_some_and(|b| b.error));
        }
    });
}

fn preview(width: u32, height: u32) -> Storyboard {
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
        .encode_image(&image::RgbImage::new(width, height))
        .unwrap();
    Storyboard {
        frames: 1,
        jpeg: jpeg.into(),
    }
}

#[test]
fn only_matching_bounded_storyboards_are_restored() {
    let dir = tempfile::tempdir().unwrap();
    let capture = |name: &str, w, h| {
        Attachment::capture_bytes(dir.path(), name.into(), &preview(w, h).jpeg).unwrap()
    };
    let name = "video-1-frames-no-audio.jpg";
    let valid = capture(name, 512, 288);
    let mut mislabeled = valid.clone();
    mislabeled.media_type = "image/png".into();
    let files = [
        valid.clone(),
        mislabeled,
        capture(name, 80, 80),
        capture(name, 1024, 864),
        capture("video-2-frames-no-audio.jpg", 512, 288),
        capture(name, 1025, 1),
        capture(name, 1, 865),
        capture("other-frames-no-audio.jpg", 512, 288),
        capture("video-1.jpg", 512, 288),
        capture("video-0-frames-no-audio.jpg", 512, 288),
        capture("video-7-frames-no-audio.jpg", 1024, 864),
        capture("video-holiday-frames-no-audio.jpg", 512, 288),
    ];
    // Legacy drafts only stored native attachment descriptors.
    let legacy = |file| SavedFile {
        file,
        video_preview: None,
    };
    let previews = video::previews(dir.path(), &files.map(legacy));
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].0, valid);
    for (count, height) in [(2, 288), (3, 576), (4, 576), (5, 864), (6, 864)] {
        let file = capture(&format!("video-{count}-frames-no-audio.jpg"), 1024, height);
        assert_eq!(
            video::previews(dir.path(), &[legacy(file)]).len(),
            1,
            "{count}"
        );
    }
}

#[test]
fn only_the_original_job_can_publish_to_its_session_and_model() {
    isolated_ui_test(|| {
        let mut app = chat(Some(true));
        let directory = app.current.as_ref().unwrap().directory.clone();
        let sheet = preview(512, 288);
        for changed in ["session", "run", "draft", "owner", "model", "group", "none"] {
            let work = app.attachment_action(Action::Drop("clip.MP4".into()));
            assert!(work.units() > 0);
            assert_eq!(app.draft_files.pending, 1);
            let mut request = Request {
                job: app.draft_files.video.as_ref().unwrap().0,
                session: app.current.as_ref().unwrap().id.clone(),
                epoch: app.run_id,
                draft: app.draft_epoch,
                owner: app.catalog_owner(),
                model: app.config.model.clone(),
                group: app.models.options.provider_group.clone(),
            };
            match changed {
                "session" => request.session.clear(),
                "run" => request.epoch += 1,
                "draft" => request.draft += 1,
                "owner" => request.owner ^= 1,
                "model" => request.model.clear(),
                "group" => request.group = Some("other".into()),
                _ => {}
            }
            finish_video(&mut app, request, Ok(sheet.clone()));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(
                app.draft_files.files.is_empty(),
                changed != "none",
                "{changed}"
            );
        }
        let mut saved = DraftFiles::load(&directory).unwrap();
        assert_eq!(saved.previews.len(), 1);
        saved.replace(&directory, saved.files.clone()).unwrap();
        assert_eq!(saved.previews.len(), 1);
    });
}

#[test]
fn cancelling_a_preview_releases_only_its_own_slot_and_ignores_late_results() {
    use crate::interaction_tests::element_texts;
    isolated_ui_test(|| {
        let mut app = chat(Some(true));
        let job = Uuid::new_v4();
        let cancel = CancellationToken::new();
        app.draft_files.video = Some((job, cancel.clone().drop_guard()));
        app.draft_files.pending = 2; // One other capture is in flight.
        let button_visible = |app: &Mercury| {
            element_texts(app.draft_files.view().map(Message::Attachment))
                .iter().any(|text| text == tr("Cancel video preview"))
        };
        let request = Request {
            job,
            session: app.current.as_ref().unwrap().id.clone(),
            epoch: app.run_id,
            draft: app.draft_epoch,
            owner: app.catalog_owner(),
            model: app.config.model.clone(),
            group: app.models.options.provider_group.clone(),
        };
        assert!(button_visible(&app));
        let _ = app.attachment_action(Action::CancelVideo(job));
        assert!(cancel.is_cancelled());
        assert_eq!(app.draft_files.pending, 1);
        assert!(!button_visible(&app));

        let _work = app.attachment_action(Action::Drop("next.mp4".into()));
        let next = app.draft_files.video.as_ref().unwrap().0;
        let _ = app.attachment_action(Action::CancelVideo(job));
        let _ = app.attachment_action(Action::VideoReady(request, Err("cancelled".into())));
        assert_eq!(app.draft_files.video.as_ref().unwrap().0, next);
        assert_eq!(app.draft_files.pending, 2);
        assert!(button_visible(&app));
        assert!(app.banner.is_none() && app.draft_files.files.is_empty());
    });
}

#[test]
fn video_reserves_one_slot_and_does_not_claim_regular_files() {
    isolated_ui_test(|| {
        let mut app = chat(Some(true));
        app.draft_files.pending = MAX_ATTACHMENTS;
        assert_eq!(
            app.attachment_action(Action::Drop("full.mp4".into()))
                .units(),
            0
        );
        app.draft_files.pending -= 1;
        assert!(
            app.attachment_action(Action::Drop("last.mp4".into()))
                .units()
                > 0
        );
        assert_eq!(app.draft_files.pending, MAX_ATTACHMENTS);
        app.advance_draft_epoch();
        app.draft_files.pending = 0;
        assert!(
            app.attachment_action(Action::Drop("plain.txt".into()))
                .units()
                > 0
        );
        assert!(app.draft_files.video.is_none());
    });
}

#[test]
fn a_malformed_clip_frees_the_pending_slot_without_attaching_a_file() {
    use iced::futures::StreamExt;
    isolated_ui_test(|| {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut app = chat(Some(true));
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("broken.mp4");
            std::fs::write(&path, b"plain text").unwrap();
            let work = app.attachment_action(Action::Drop(path));
            assert_eq!(app.draft_files.pending, 1);
            let mut stream = iced_runtime::task::into_stream(work).unwrap();
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(Message::Attachment(action)) = action {
                    let _ = app.attachment_action(action);
                }
            }
            assert_eq!(app.draft_files.pending, 0);
            assert!(app.draft_files.video.is_none() && app.draft_files.files.is_empty());
            assert!(app.banner.as_ref().is_some_and(|b| b.error));
        });
    });
}

#[test]
fn a_changed_model_or_replaced_draft_cannot_accept_video_frames() {
    isolated_ui_test(|| {
        let mut app = chat(Some(true));
        let work = app.attachment_action(Action::Drop("unused.mp4".into()));
        assert!(work.units() > 0);
        let request = Request {
            job: app.draft_files.video.as_ref().unwrap().0,
            session: app.current.as_ref().unwrap().id.clone(),
            epoch: app.run_id,
            draft: app.draft_epoch,
            owner: app.catalog_owner(),
            model: app.config.model.clone(),
            group: None,
        };
        let sheet = Storyboard {
            frames: 1,
            jpeg: vec![255, 216, 255].into(),
        };
        app.config.model = "another".into();
        finish_video(&mut app, request.clone(), Ok(sheet.clone()));
        assert!(app.draft_files.files.is_empty());
        assert_eq!(app.draft_files.pending, 0);
        app.config.model = request.model.clone();
        let _ = app.attachment_action(Action::Drop("next.mp4".into()));
        assert_eq!(app.draft_files.pending, 1);
        finish_video(&mut app, request, Ok(sheet));
        assert_eq!(app.draft_files.pending, 1);
        app.advance_draft_epoch();
        assert!(app.draft_files.video.is_none());
        assert!(app.draft_files.files.is_empty());
    });
}

#[test]
#[ignore = "requires local FFmpeg"]
fn short_video_stays_on_the_selected_draft_as_one_reviewable_image() {
    use crate::interaction_tests::{Window, in_isolated_profile, start_local_profile};
    use base64::Engine;
    if !in_isolated_profile() {
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        use axum::{Json, Router, routing::post};
        use serde_json::Value;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let router=Router::new().route("/openai/v1/responses",post(move|Json(body):Json<Value>|{
            sent.send(body).unwrap();
            async {([("content-type","text/event-stream")],
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n")}
        }));
        let config = mercury_engine::Config {
            kind: mercury_engine::ProviderKind::OpenCodeGo,
            api_key: "fixture".into(),
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            model: "gpt-6-luna".into(),
            ..Default::default()
        };
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let selected = config.model.clone();
        let (_gateway, _owner) = start_local_profile(config.clone()).await;
        let mut window = Window::new();
        window.until(|app| app.chat.ready && app.current.is_some()).await;
        // Preferences omit the test credential. Reapply it in memory on the same local route.
        window.app.config = config;
        window.app.models.options.api_protocol = Some("responses".into());
        let before = window.app.current.clone().unwrap();
        let request = window.app.catalog_request();
        let model = Model { id: selected.clone(), recommended_api: Some("responses".into()), supports_vision: Some(true), ..Default::default() };
        window.dispatch(Message::Models(models::Action::Loaded(
            request,
            Ok((window.app.config.base_url.clone(), vec![model])),
        )));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.mp4");
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=128x72:rate=10",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=16000:cl=mono",
                    "-c:a",
                    "aac",
                    "-t",
                    "0.2",
                    "-threads",
                    "1",
                    "-c:v",
                    "mpeg4"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        // With the plugin absent, the normal file path must reject the original clip.
        assert!(
            capture_selection(before.directory.clone(), path.clone(), vec![])
                .await
                .is_err()
        );
        window.dispatch(Message::Attachment(Action::Drop(path)));
        window.until(|app| app.draft_files.pending == 0).await;
        let app = &window.app;
        assert_eq!(app.current.as_ref().unwrap().id, before.id);
        assert_eq!(app.config.model, selected);
        assert_eq!(app.draft_files.pending, 0);
        let draft = DraftFiles::load(&before.directory).unwrap();
        assert_eq!(draft.files.len(), 1);
        assert_eq!(draft.previews.len(), 1);
        assert_eq!(app.draft_files.previews.len(), 1);
        assert_eq!(draft.files[0].media_type, "image/jpeg");
        assert_eq!(draft.files[0].name, "video-1-frames-no-audio.jpg");
        assert!(app.banner.as_ref().unwrap().text.contains("Audio"));
        assert!(!app.running);
        let reviewed = draft.files[0].data(&before.directory).unwrap();
        assert!(received.try_recv().is_err(), "preparing the preview must not submit it");
        // Reopen the draft after the catalog stops advertising image input.
        window.app.draft_files = draft;
        let set_vision = |app: &mut Mercury, enabled| {
            let model = app
                .models
                .catalog
                .iter_mut()
                .find(|m| m.id == selected)
                .unwrap();
            model.supports_vision = Some(enabled);
        };
        set_vision(&mut window.app, false);
        window.send("Describe the frames");
        window.until(|app| !app.chat.submitting).await;
        assert!(
            window.app.banner.as_ref()
                .is_some_and(|b| b.error && b.text.contains("image-capable model"))
        );
        assert!(window.app.history.turns.is_empty());
        assert_eq!(window.app.draft_files.files.len(), 1);
        assert!(
            received.try_recv().is_err(),
            "a text-only route must not receive the preview"
        );

        assert_eq!(window.app.composer.text().trim(), "Describe the frames");
        set_vision(&mut window.app, true);
        window.dispatch(Message::Send);
        window.until(|app| !app.running && !app.chat.submitting && !app.history.turns.is_empty()).await;
        assert_eq!(window.app.current.as_ref().unwrap().id, before.id);
        assert_eq!(window.app.config.model, selected);
        let turn = window.app.history.turns.last().unwrap();
        assert_eq!(turn.status, mercury_engine::Status::Complete);
        let body = received.try_recv().expect("the selected Responses route must receive the image");
        assert!(received.try_recv().is_err());
        assert_eq!(body["model"], selected);
        assert!(!body.to_string().contains("video_preview"));
        let parts: Vec<_> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["content"].as_array())
            .flatten()
            .collect();
        let images: Vec<_> = parts
            .iter()
            .filter(|v| v["type"] == "input_image")
            .collect();
        assert_eq!(images.len(), 1);
        let url = images[0]["image_url"].as_str().unwrap();
        let payload = url.strip_prefix("data:image/jpeg;base64,").unwrap();
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(payload).unwrap(), reviewed);
        assert!(
            !parts
                .iter()
                .any(|v| v["type"] == "input_audio" || v["type"] == "input_file")
        );
        server.abort();
    });
}

#[test]
fn only_the_saved_video_retains_the_sampling_notice() {
    isolated_ui_test(|| {
        let dir = tempfile::tempdir().unwrap();
        let mut draft = DraftFiles::default();
        let sheet = preview(512, 288);
        let photo = Attachment::capture_bytes(dir.path(), "still.jpg".into(), &sheet.jpeg).unwrap();
        admit_video(&mut draft, dir.path(), sheet).unwrap();
        draft
            .append(dir.path(), Selection::File(photo.clone()))
            .unwrap();

        let mut saved = DraftFiles::load(dir.path()).unwrap();
        let notices = |draft: &DraftFiles| {
            crate::interaction_tests::element_texts(draft.view().map(Message::Attachment))
                .into_iter()
                .filter(|line| line.contains("12 seconds") && line.contains("Audio"))
                .count()
        };
        assert_eq!(notices(&saved), 1);
        let video = saved.files[0].clone();
        assert!(saved.preview_for(&video).is_some());
        assert!(saved.preview_for(&photo).is_none());
        let raw = std::fs::read(dir.path().join("draft-attachments.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Vec<Attachment>>(&raw).unwrap(),
            saved.files
        );
        assert!(
            serde_json::from_slice::<serde_json::Value>(&raw).unwrap()[0]["video_preview"] == true
        );
        saved.replace(dir.path(), vec![photo]).unwrap();
        assert!(saved.previews.is_empty());
        assert_eq!(notices(&saved), 0);

        // Reattaching the exact same JPEG as a regular file does not make it a preview.
        saved.append(dir.path(), Selection::File(video)).unwrap();
        let mut saved = DraftFiles::load(dir.path()).unwrap();
        assert!(saved.previews.is_empty());
        assert_eq!(notices(&saved), 0);

        // Preparing the video again promotes that file without duplicating it.
        admit_video(&mut saved, dir.path(), preview(512, 288)).unwrap();
        let restored = DraftFiles::load(dir.path()).unwrap();
        assert_eq!(restored.files.len(), 2);
        assert_eq!(notices(&restored), 1);
        assert!(restored.preview_for(&restored.files[0]).is_none());
        assert!(restored.preview_for(&restored.files[1]).is_some());
    });
}

#[test]
fn a_failed_preview_promotion_leaves_the_photo_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let sheet = preview(512, 288);
    let photo = Attachment::capture_bytes(
        dir.path(),
        "video-1-frames-no-audio.jpg".into(),
        &sheet.jpeg,
    )
    .unwrap();
    let mut draft = DraftFiles::default();
    draft
        .append(dir.path(), Selection::File(photo.clone()))
        .unwrap();
    let path = dir.path().join("draft-attachments.json");
    std::fs::rename(&path, dir.path().join("original.json")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(admit_video(&mut draft, dir.path(), sheet).is_err());
    assert_eq!(draft.files, [photo]);
    assert_eq!(draft.saved[0].video_preview, Some(false));
    assert!(draft.previews.is_empty());
}

#[test]
fn unrelated_edits_keep_legacy_and_marked_previews_when_rendering_is_unavailable() {
    for legacy in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut draft = DraftFiles::default();
        let sheet = preview(512, 288);
        admit_video(&mut draft, dir.path(), sheet.clone()).unwrap();
        let path = dir.path().join("draft-attachments.json");
        if legacy {
            std::fs::write(&path, serde_json::to_vec(&draft.files).unwrap()).unwrap();
        }
        let blob = draft.files[0].blob_path(dir.path());
        std::fs::write(&blob, b"damaged").unwrap();
        let mut loaded = DraftFiles::load(dir.path()).unwrap();
        assert!(loaded.previews.is_empty());
        let note = Attachment::capture_bytes(dir.path(), "note.txt".into(), b"hello").unwrap();
        loaded.append(dir.path(), Selection::File(note)).unwrap();
        std::fs::write(blob, &sheet.jpeg).unwrap();
        let restored = DraftFiles::load(dir.path()).unwrap();
        assert_eq!(restored.saved[0].video_preview, (!legacy).then_some(true));
        assert_eq!(restored.previews.len(), 1);
    }
}

#[test]
fn eight_previews_leave_space_for_the_composer_at_minimum_window_size() {
    use iced_core::{layout::Limits, renderer::Headless, widget::Tree};
    isolated_ui_test(|| {
        let temp = tempfile::tempdir().unwrap();
        let mut draft = DraftFiles::default();
        for i in 0..MAX_ATTACHMENTS {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
                .encode(
                    &[(i * 24) as u8, 0, 0],
                    1,
                    1,
                    image::ExtendedColorType::Rgb8,
                )
                .unwrap();
            let sheet = Storyboard {
                frames: 1,
                jpeg: jpeg.into(),
            };
            admit_video(&mut draft, temp.path(), sheet).unwrap();
        }
        assert_eq!(draft.previews.len(), MAX_ATTACHMENTS);
        let labels = crate::interaction_tests::element_texts(draft.view().map(Message::Attachment));
        assert_eq!(
            labels
                .iter()
                .filter(|s| *s == video::sampling_notice())
                .count(),
            1
        );
        let extra = preview(3, 2);
        let file =
            Attachment::preview_bytes("video-1-frames-no-audio.jpg".into(), &extra.jpeg).unwrap();
        assert!(admit_video(&mut draft, temp.path(), extra).is_err());
        assert!(!file.blob_path(temp.path()).exists());
        assert_eq!(draft.files.len(), MAX_ATTACHMENTS);
        let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
            crate::appearance::UI_FONT,
            16.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let mut view = draft.view();
        let mut tree = Tree::new(&view);
        let node = view.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 620.0)),
        );
        assert!((66.0..=148.0).contains(&node.size().height));
    });
}

#[test]
fn reattaching_a_preview_repairs_a_damaged_snapshot_without_a_duplicate() {
    let temp = tempfile::tempdir().unwrap();
    let mut draft = DraftFiles::default();
    let sheet = Storyboard {
        frames: 1,
        jpeg: vec![255, 216, 255, 217].into(),
    };
    admit_video(&mut draft, temp.path(), sheet.clone()).unwrap();
    std::fs::write(draft.files[0].blob_path(temp.path()), b"damaged").unwrap();
    admit_video(&mut draft, temp.path(), sheet).unwrap();
    assert_eq!(draft.files.len(), 1);
    assert!(draft.files[0].validate_snapshot(temp.path()).is_ok());
    draft.replace(temp.path(), vec![]).unwrap();
    assert!(draft.previews.is_empty());
}
