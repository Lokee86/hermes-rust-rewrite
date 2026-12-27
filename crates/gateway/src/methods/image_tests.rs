//! Regression tests for the image staging red-team findings: caps are
//! checked before any blob write, forged attachment objects cannot
//! resurrect detached images, and declared types must match magic bytes.
use super::*;

fn local_peer() -> Peer {
    Peer { id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false }
}

fn remote_peer() -> Peer {
    Peer { id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: false, provider_admin: false, verified_identity: None, member: None, principal: None, allow_unattached: false }
}

fn png(width: u32, height: u32, size: usize) -> Vec<u8> {
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.extend_from_slice(&13u32.to_be_bytes());
    data.extend_from_slice(b"IHDR");
    data.extend_from_slice(&width.to_be_bytes());
    data.extend_from_slice(&height.to_be_bytes());
    data.resize(size.max(data.len()), 0);
    data
}

async fn started_session() -> (tempfile::TempDir, RunningGateway, String, Peer) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = local_peer();
    let sid = gateway.shared.dispatch("session.create", &json!({"title":"Images"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    gateway.shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    // Callers must reuse this exact peer: resume attaches the session
    // to this socket, and a fresh peer reads as not attached.
    (dir, gateway, sid, local)
}

fn blob_names(live: &LiveSession) -> Vec<String> {
    let dir = live.dir.join("attachments");
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn bmp_uploads_are_staged_as_png_and_admitted() {
    use base64::Engine as _;
    let bmp = |pixel: [u8; 3]| {
        let mut data = b"BM".to_vec();
        data.extend_from_slice(&62u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&54u32.to_le_bytes());
        data.extend_from_slice(&40u32.to_le_bytes());
        data.extend_from_slice(&2i32.to_le_bytes());
        data.extend_from_slice(&1i32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&24u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&8u32.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&pixel);
        data.extend_from_slice(&[0xff, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(data.len(), 62);
        data
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bmp([0x00, 0x00, 0xff]));
    for (filename, expected) in [("photo.bmp", "photo.png"), ("PHOTO.BMP", "PHOTO.png"), ("", "image.png")] {
        let (_dir, gateway, sid, local) = started_session().await;
        let attached = gateway.shared
            .dispatch("image.attach_bytes", &json!({
                "session_id":sid, "content_base64":encoded, "filename":filename,
            }), &local)
            .await
            .unwrap();
        assert_eq!(attached["name"], expected);
        let live = gateway.shared.session(&sid).await.unwrap();
        let (staged, preview) = {
            let view = lock(&live.view);
            let (path, attachment) = view.authority.staged.iter().next().unwrap();
            (path.clone(), attachment.clone())
        };
        assert_eq!(attached["path"], staged);
        assert_eq!((preview.name.as_str(), preview.media_type.as_str()), (expected, "image/png"));
        let blob = preview.data(&live.dir).unwrap();
        assert!(blob.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(attached["bytes"], blob.len());
        // The staged path is admitted as a PNG snapshot.
        gateway.shared
            .dispatch("prompt.submit", &json!({
                "session_id":sid, "request_id":"bmp-turn", "text":"look",
                "attachments":[{"path":staged, "mime":"image/png"}],
            }), &local)
            .await
            .unwrap();
        let receipt = lock(&live.view).authority.receipts.back().unwrap().clone();
        assert_eq!(receipt.attachments[0].media_type, "image/png");
        gateway.shutdown().await.unwrap();
    }
    let (dir, gateway, sid, local) = started_session().await;
    let live = gateway.shared.session(&sid).await.unwrap();
    for (filename, media) in [("lie.png", "image/bmp"), ("ok.bmp", "image/jpeg")] {
        let result = gateway.shared.dispatch("image.attach_bytes", &json!({
            "session_id":sid, "content_base64":format!("data:{media};base64,{encoded}"), "filename":filename,
        }), &local).await.unwrap_err();
        assert!(result.message.contains("does not match"), "{}", result.message);
    }
    assert!(blob_names(&live).is_empty());
    let path = dir.path().join("local.BMP");
    fs::write(&path, bmp([0x00, 0x00, 0xff])).unwrap();
    let attached = gateway.shared.dispatch("image.attach", &json!({"session_id":sid, "path":path}), &local).await.unwrap();
    assert_eq!(attached["name"], "local.png");
    assert_eq!(lock(&live.view).authority.staged.values().next().unwrap().media_type, "image/png");
    gateway.shutdown().await.unwrap();

    // Undecodable BMP data refuses instead of staging a corrupt image.
    let (_dir, gateway, sid, local) = started_session().await;
    let broken = base64::engine::general_purpose::STANDARD.encode(b"BM".iter().chain(b"not a bitmap").copied().collect::<Vec<_>>());
    let probe = gateway.shared
        .dispatch("image.attach_bytes", &json!({
            "session_id":sid, "content_base64":broken, "filename":"photo.bmp",
        }), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("unreadable BMP"), "{}", probe.message);
    let live = gateway.shared.session(&sid).await.unwrap();
    assert!(lock(&live.view).authority.staged.is_empty());
    assert!(blob_names(&live).is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn refused_image_staging_leaves_no_new_blob() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    let attach = |bytes: Vec<u8>| {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let sid = sid.clone();
        let local = local.clone();
        async move { shared.dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded}), &local).await }
    };
    // Combined cap refusal writes no blob.
    attach(png(1, 1, 3 * 1024 * 1024)).await.unwrap();
    attach(png(2, 1, 3 * 1024 * 1024)).await.unwrap();
    let live = shared.session(&sid).await.unwrap();
    let before = blob_names(&live);
    assert_eq!(before.len(), 2);
    let probe = attach(png(3, 1, 3 * 1024 * 1024)).await.unwrap_err();
    assert!(probe.message.contains("combined limit"), "{}", probe.message);
    assert_eq!(blob_names(&live), before);
    assert_eq!(lock(&live.view).authority.staged.len(), 2);
    // Count cap refusal writes no blob either.
    for width in 10..16 {
        attach(png(width, 1, 64)).await.unwrap();
    }
    let before = blob_names(&live);
    assert_eq!(before.len(), 8);
    let probe = attach(png(99, 1, 64)).await.unwrap_err();
    assert!(probe.message.contains("too many staged"), "{}", probe.message);
    assert_eq!(blob_names(&live), before);
    assert_eq!(lock(&live.view).authority.staged.len(), 8);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn all_padding_oversize_attach_bytes_refuses_without_panicking() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    // Regression: the size estimate underflowed on all-`=` input.
    let oversize = "=".repeat(4 * mercury_engine::MAX_ATTACHMENT_BYTES as usize / 3 + 8);
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":oversize}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("not valid base64"), "{}", probe.message);
    let live = shared.session(&sid).await.unwrap();
    assert!(lock(&live.view).authority.staged.is_empty());
    assert!(blob_names(&live).is_empty());
    // The session still stages honest bytes afterwards.
    let encoded = base64::engine::general_purpose::STANDARD.encode(png(2, 3, 24));
    shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.png"}), &local)
        .await
        .unwrap();
    assert_eq!(lock(&live.view).authority.staged.len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn forged_attachment_object_cannot_resurrect_a_detached_image() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png(2, 3, 24));
    let attached = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":encoded,"filename":"pixel.png"}), &local)
        .await
        .unwrap();
    let live = shared.session(&sid).await.unwrap();
    let forged = {
        let view = lock(&live.view);
        serde_json::to_value(view.authority.staged.values().next().unwrap()).unwrap()
    };
    assert_eq!(forged["media_type"], "image/png");
    assert!(forged.get("path").is_none());
    // Legitimate flow preserved: the full object from staging submits
    // while its snapshot is still staged.
    shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"legit-1","text":"look","attachments":[forged.clone()]}), &local)
        .await
        .unwrap();
    {
        let view = lock(&live.view);
        // Admission hands the snapshot to the receipt but retains the
        // staged entry (the pre-existing `file.attach` allowlist
        // semantics); only `image.detach` removes it.
        assert_eq!(view.authority.staged.len(), 1);
        let receipt = view.authority.receipts.back().unwrap();
        assert_eq!(receipt.attachments.len(), 1);
        assert_eq!(receipt.attachments[0].media_type, "image/png");
        assert_eq!(receipt.attachments[0].name, "pixel.png");
    }
    let detached = shared
        .dispatch("image.detach", &json!({"session_id":sid,"path":attached["path"].clone()}), &local)
        .await
        .unwrap();
    assert_eq!(detached, json!({"detached":true,"count":0}));
    // The same forged object (no `path`) now refuses at generation 1 for
    // a remote canonical peer, even though the blob file still exists on
    // disk. The staged-membership fence applies to every non-local peer;
    // only the local-native desktop draft flow is exempt (covered by
    // `local_native_unstaged_draft_objects_submit_without_gateway_staging`).
    let remote = remote_peer();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &remote).await.unwrap();
    let probe = shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"forged-1","text":"look","attachments":[forged]}), &remote)
        .await
        .unwrap_err();
    assert!(probe.message.contains("not staged"), "{}", probe.message);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn file_attach_enforces_staged_caps_without_writing_blobs() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    let attach_file = |sid: String, name: String, bytes: Vec<u8>| {
        let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes));
        let local = local.clone();
        async move { shared.dispatch("file.attach", &json!({"session_id":sid,"name":name,"data_url":url}), &local).await }
    };
    // Count cap on the shared staged map.
    for width in 1..=8u32 {
        attach_file(sid.clone(), format!("p{width}.png"), png(width, 1, 64)).await.unwrap();
    }
    let live = shared.session(&sid).await.unwrap();
    let before = blob_names(&live);
    assert_eq!(before.len(), 8);
    let probe = attach_file(sid.clone(), "p9.png".into(), png(9, 1, 64)).await.unwrap_err();
    assert!(probe.message.contains("too many staged"), "{}", probe.message);
    assert_eq!(blob_names(&live), before);
    // Combined cap in a fresh session.
    let sid2 = shared.dispatch("session.create", &json!({"title":"Files"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid2}), &local).await.unwrap();
    attach_file(sid2.clone(), "a.png".into(), png(1, 1, 3 * 1024 * 1024)).await.unwrap();
    attach_file(sid2.clone(), "b.png".into(), png(2, 1, 3 * 1024 * 1024)).await.unwrap();
    let live2 = shared.session(&sid2).await.unwrap();
    let before2 = blob_names(&live2);
    let probe = attach_file(sid2.clone(), "c.png".into(), png(3, 1, 3 * 1024 * 1024)).await.unwrap_err();
    assert!(probe.message.contains("combined limit"), "{}", probe.message);
    assert_eq!(blob_names(&live2), before2);
    assert_eq!(before2.len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn declared_type_mismatches_refuse_path_and_data_url_images() {
    use base64::Engine as _;
    let (dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    // Path variant: PNG bytes in a `.jpg` file refuse on extension vs magic.
    let host = dir.path().join("wrong.jpg");
    fs::write(&host, png(6, 7, 24)).unwrap();
    let probe = shared
        .dispatch("image.attach", &json!({"session_id":sid,"path":host}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("does not match"), "{}", probe.message);
    // Bytes variant: a data URL declaring JPEG around PNG bytes refuses.
    let encoded = base64::engine::general_purpose::STANDARD.encode(png(2, 3, 24));
    let probe = shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":format!("data:image/jpeg;base64,{encoded}"),"filename":"pixel.png"}), &local)
        .await
        .unwrap_err();
    assert!(probe.message.contains("does not match"), "{}", probe.message);
    assert!(!probe.message.contains(&encoded[..16]), "{}", probe.message);
    let live = shared.session(&sid).await.unwrap();
    assert!(lock(&live.view).authority.staged.is_empty());
    assert!(blob_names(&live).is_empty());
    // Honest declarations still stage.
    shared
        .dispatch("image.attach_bytes", &json!({"session_id":sid,"content_base64":format!("data:image/png;base64,{encoded}")}), &local)
        .await
        .unwrap();
    assert_eq!(lock(&live.view).authority.staged.len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn forged_text_object_cannot_resurrect_a_detached_file() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    let url = format!(
        "data:text/plain;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(b"notes text")
    );
    let attached = shared
        .dispatch("file.attach", &json!({"session_id":sid,"name":"notes.txt","data_url":url}), &local)
        .await
        .unwrap();
    let forged = attached["attachment"].clone();
    assert_eq!(forged["media_type"], "text/plain");
    assert_eq!(forged["name"], "notes.txt");
    assert!(forged.get("path").is_none());
    let live = shared.session(&sid).await.unwrap();
    // Legitimate flow preserved: the staged text object submits while
    // its snapshot is still staged, at generation 1.
    shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"legit-text-1","text":"read","attachments":[forged.clone()]}), &local)
        .await
        .unwrap();
    {
        let view = lock(&live.view);
        assert_eq!(view.authority.staged.len(), 1);
        let receipt = view.authority.receipts.back().unwrap();
        assert_eq!(receipt.attachments.len(), 1);
        assert_eq!(receipt.attachments[0].media_type, "text/plain");
        assert_eq!(receipt.attachments[0].name, "notes.txt");
    }
    let detached = shared
        .dispatch("image.detach", &json!({"session_id":sid,"path":attached["path"].clone()}), &local)
        .await
        .unwrap();
    assert_eq!(detached, json!({"detached":true,"count":0}));
    // The same forged text object (no `path`) now refuses at
    // generation 1 for a remote canonical peer, even though the blob
    // file still exists on disk.
    let remote = remote_peer();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &remote).await.unwrap();
    let probe = shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"forged-text-1","text":"read","attachments":[forged]}), &remote)
        .await
        .unwrap_err();
    assert!(probe.message.contains("not staged"), "{}", probe.message);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn same_digest_restage_with_new_name_passes_at_count_cap() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    for width in 1..=8u32 {
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png(width, 1, 64))
        );
        shared
            .dispatch("file.attach", &json!({"session_id":sid,"name":format!("p{width}.png"),"data_url":url}), &local)
            .await
            .unwrap();
    }
    let live = shared.session(&sid).await.unwrap();
    assert_eq!(lock(&live.view).authority.staged.len(), 8);
    assert_eq!(blob_names(&live).len(), 8);
    // Same bytes under a new name: the digest is already staged, so
    // this replaces that entry in place instead of refusing at the cap.
    let url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png(1, 1, 64))
    );
    let restaged = shared
        .dispatch("file.attach", &json!({"session_id":sid,"name":"renamed.png","data_url":url}), &local)
        .await
        .unwrap();
    assert_eq!(restaged["name"], "renamed.png");
    {
        let view = lock(&live.view);
        assert_eq!(view.authority.staged.len(), 8);
        assert!(view.authority.staged.values().any(|entry| entry.name == "renamed.png"));
        assert!(!view.authority.staged.values().any(|entry| entry.name == "p1.png"));
    }
    assert_eq!(blob_names(&live).len(), 8);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn local_native_unstaged_draft_objects_submit_without_gateway_staging() {
    let (dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    let live = shared.session(&sid).await.unwrap();
    // Desktop-style capture: the picker file is captured client-side
    // into the session attachments dir (`Attachment::capture`, as the
    // desktop `DraftFiles` flow does) and held as a draft object. No
    // `file.attach` / `image.attach` staging ever happens, so the
    // gateway staged set stays empty.
    let picked = dir.path().join("notes.txt");
    fs::write(&picked, b"draft notes").unwrap();
    let draft = mercury_engine::Attachment::capture(&live.dir, &picked).unwrap();
    assert!(lock(&live.view).authority.staged.is_empty());
    let object = serde_json::to_value(&draft).unwrap();
    assert!(object.get("path").is_none());
    // The local-native submit of the full object passes at generation 1
    // (integrity is still checked against the captured blob).
    shared
        .dispatch("prompt.submit", &json!({"session_id":sid,"request_id":"draft-text-1","text":"read","attachments":[object]}), &local)
        .await
        .unwrap();
    {
        let view = lock(&live.view);
        assert!(view.authority.staged.is_empty());
        let receipt = view.authority.receipts.back().unwrap();
        assert_eq!(receipt.route_generation, 1);
        assert_eq!(receipt.attachments, vec![draft]);
    }
    // The image draft flow (round-1 regression) in a second session.
    let sid2 = shared.dispatch("session.create", &json!({"title":"Draft image"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid2}), &local).await.unwrap();
    let live2 = shared.session(&sid2).await.unwrap();
    let picked_image = dir.path().join("pixel.png");
    fs::write(&picked_image, png(2, 3, 24)).unwrap();
    let draft_image = mercury_engine::Attachment::capture(&live2.dir, &picked_image).unwrap();
    assert!(lock(&live2.view).authority.staged.is_empty());
    let object = serde_json::to_value(&draft_image).unwrap();
    assert!(object.get("path").is_none());
    shared
        .dispatch("prompt.submit", &json!({"session_id":sid2,"request_id":"draft-image-1","text":"look","attachments":[object]}), &local)
        .await
        .unwrap();
    {
        let view = lock(&live2.view);
        assert!(view.authority.staged.is_empty());
        let receipt = view.authority.receipts.back().unwrap();
        assert_eq!(receipt.route_generation, 1);
        assert_eq!(receipt.attachments, vec![draft_image]);
        assert_eq!(receipt.attachments[0].media_type, "image/png");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_image_detach_keeps_the_persisted_snapshot() {
    use base64::Engine as _;
    let (_dir, gateway, sid, local) = started_session().await;
    let shared = &gateway.shared;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png(2, 3, 24));
    let image = shared.dispatch("image.attach_bytes", &json!({
        "session_id":sid,"content_base64":encoded,"filename":"pixel.png",
    }), &local).await.unwrap();
    let path = image["path"].as_str().unwrap();
    let live = shared.session(&sid).await.unwrap();
    let dir = live.dir.clone();
    let generation = {
        let mut view = lock(&live.view);
        view.authority.route.generation += 1;
        view.authority.persist(&live.writer, None).unwrap();
        view.authority.route.generation
    };
    let stale = shared.dispatch("image.detach", &json!({
        "session_id":sid, "path":path,
    }), &local).await.unwrap_err();
    assert_eq!(stale.data["reason"], "stale_route");
    assert_eq!(stale.data["route_generation"], generation);
    assert!(lock(&live.view).authority.staged.contains_key(path));
    drop(live);
    gateway.shutdown().await.unwrap();

    let (_, saved) = mercury_engine::read_conversation(&dir).unwrap();
    let reopened: Authority = serde_json::from_value(saved.unwrap()).unwrap();
    assert_eq!(reopened.route.generation, generation);
    assert_eq!(reopened.staged[path].name, "pixel.png");
}
