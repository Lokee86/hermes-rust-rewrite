use super::*;

fn item(kind: Kind, value: &str) -> Artifact {
    Artifact { id: value.into(), kind, value: value.into(), label: "x".into(), session_id: "s".into(), session_title: "Chat".into(), timestamp: 0.0, base_dir: PathBuf::new() }
}

#[test]
fn a_finished_turn_refreshes_only_its_own_pictures_and_keeps_the_viewer_open() {
    use crate::artifacts::RefreshKind;
    let mut page = State::default();
    let updated = ["new".to_owned(), "rewritten".to_owned()].into_iter().collect();
    let image = Picture { handle: image::Handle::from_rgba(1, 1, vec![0; 4]), width: 1, height: 1 };
    page.thumbs.insert("new".into(), Load::Missing);
    page.thumbs.insert("rewritten".into(), Load::Ready(image.clone()));
    page.thumbs.insert("other".into(), Load::Missing);
    page.full = Some(("other".into(), Some(Err("invalid image".into()))));
    page.reload(RefreshKind::Turn, &updated);
    assert!(!page.thumbs.contains_key("new") && !page.thumbs.contains_key("rewritten"));
    assert!(page.thumbs.contains_key("other") && page.full.is_some());

    page.full = Some(("new".into(), Some(Err("missing".into()))));
    page.reload(RefreshKind::Turn, &updated);
    assert!(page.full.is_none());

    page.preview = Some("new".into());
    page.full = Some(("new".into(), None));
    page.reload(RefreshKind::Turn, &updated);
    assert!(page.full.is_none());
    page.preview = Some("rewritten".into());
    page.lightbox = true;
    page.zoom = Some(1.5);
    page.full = Some(("rewritten".into(), Some(Ok(image))));
    page.reload(RefreshKind::Turn, &updated);
    assert!(page.full.is_none());
    assert_eq!(page.preview.as_deref(), Some("rewritten"));
    assert!(page.lightbox && page.zoom == Some(1.5));
    page.close();
    assert!(page.full.is_none());
    page.reload(RefreshKind::Explicit, &updated);
    assert!(page.thumbs.is_empty() && page.full.is_none());
}

#[test]
fn late_picture_decodes_cannot_replace_a_reopened_image() {
    let id = "report.png".to_owned();
    let index = model::Index { artifacts: vec![item(Kind::Image, &id)], ..Default::default() };
    let mut library = Artifacts { index: Some(index.into()), ..Default::default() };
    let _ = update(&mut library, Msg::View(id.clone()));
    let _ = due(&mut library);
    let old = library.portal.decode_generation;
    library.portal.close();
    library.portal.reload(crate::artifacts::RefreshKind::Turn, &[id.clone()].into_iter().collect());
    let _ = update(&mut library, Msg::View(id.clone()));
    let (thumbs, full) = due(&mut library);
    assert_eq!(thumbs.len(), 1);
    assert!(full.is_some());
    let new = library.portal.decode_generation;
    // An unrelated sync must still accept both outstanding requests.
    let (thumbs, full) = due(&mut library);
    assert!(thumbs.is_empty() && full.is_none());
    assert_ne!(new, library.portal.decode_generation);
    let image = Picture { handle: image::Handle::from_rgba(1, 1, vec![0; 4]), width: 1, height: 1 };
    let _ = update(&mut library, Msg::Thumb(new, id.clone(), Ok(image.clone())));
    let _ = update(&mut library, Msg::Full(new, id.clone(), Ok(image)));
    let _ = update(&mut library, Msg::Thumb(old, id.clone(), Err("stale".into())));
    let _ = update(&mut library, Msg::Full(old, id.clone(), Err("stale".into())));
    assert!(matches!(library.portal.thumbs.get(&id), Some(Load::Ready(_))));
    assert!(matches!(library.portal.full, Some((_, Some(Ok(_))))));
    library.portal.reload(crate::artifacts::RefreshKind::Turn, &[id.clone()].into_iter().collect());
    let (thumbs, full) = due(&mut library);
    assert_eq!(thumbs.len(), 1);
    assert_eq!(full.unwrap().id, id);
    let _ = update(&mut library, Msg::Full(new, id, Err("stale".into())));
    assert!(matches!(library.portal.full, Some((_, None))));
}

#[test]
fn a_link_is_named_from_its_readable_slug_else_its_host_and_path() {
    assert_eq!(slug_title("https://example.com/guides/getting-started.html"), "Getting Started");
    // An identifier keeps its exact casing; a pure id segment is skipped for the one before it.
    assert_eq!(slug_title("https://github.com/org/repo/releases/tag/v1.0.1"), "v1.0.1");
    assert_eq!(slug_title("https://news.example.com/world/story-about-tides/12345"), "Story About Tides");
    assert_eq!(slug_title("https://www.example.com/a/"), "example.com/a");
    assert_eq!(slug_title("https://docs.example.com/caf%C3%A9_menu"), "Café Menu");
    assert_eq!(host_path_label("https://www.example.com/path/"), "example.com/path");
    assert_eq!(host_path_label("not a url"), "not a url");
}

#[test]
fn a_row_wears_its_extension_else_its_kind() {
    assert_eq!(type_tag(&item(Kind::File, "/tmp/report.md")), "md");
    assert_eq!(type_tag(&item(Kind::Image, "/tmp/photo.png?v=2")), "png");
    assert_eq!(type_tag(&item(Kind::Image, "data:image/webp;base64,AAAA")), "webp");
    assert_eq!(type_tag(&item(Kind::File, "/tmp/Makefile")), "file");
    assert_eq!(type_tag(&item(Kind::Link, "https://example.com/a.pdf")), "link");
}

#[test]
fn the_lightbox_localizes_actions_and_source_but_keeps_the_chat_title() {
    use crate::i18n::{Language, activate};
    use crate::interaction_tests::element_texts;

    let images = vec![item(Kind::Image, "first.png"), item(Kind::Image, "風景")];
    let index = model::Index { artifacts: images, ..Default::default() };
    let mut library = Artifacts { index: Some(index.into()), ..Default::default() };
    let _ = update(&mut library, Msg::View("風景".into()));
    assert!(lightbox(&library).is_none());
    let _ = update(&mut library, Msg::Enlarge);
    for (language, open, download, source) in [
        (Language::Simplified, "打开聊天", "下载", "图片 · 来自“Chat” · "),
        (Language::Traditional, "開啟聊天", "下載", "圖片 · 來自「Chat」 · "),
    ] {
        activate(Some(language));
        let labels = element_texts(lightbox(&library).unwrap().map(crate::Message::Artifacts));
        for expected in [open, download, "2 / 2"] {
            assert!(labels.iter().any(|label| label == expected), "{expected} missing from {labels:?}");
        }
        assert!(labels.iter().any(|label| label.starts_with(source)), "{labels:?}");
    }
    let _ = update(&mut library, Msg::CloseLightbox);
    assert!(lightbox(&library).is_none());
}

#[test]
fn chinese_badges_keep_file_extensions_and_download_names_intact() {
    use crate::i18n::{Language, activate};
    let inline = item(Kind::Image, "data:image/webp;base64,AAAA");
    for (language, file, link) in [
        (Language::Simplified, "文件", "链接"),
        (Language::Traditional, "檔案", "連結"),
    ] {
        activate(Some(language));
        assert_eq!(type_badge(&item(Kind::File, "草稿")), file);
        assert_eq!(type_badge(&item(Kind::Link, "https://example.com/a.pdf")), link);
        assert_eq!(type_badge(&inline), "WEBP");
        let saved = save_with(&inline, |_, name| {
            assert_eq!(name, "image.webp");
            Ok(None)
        }).unwrap();
        assert!(saved.is_none());
    }
}

#[test]
fn a_long_path_keeps_its_start_and_its_file_name_on_one_line() {
    assert_eq!(path_label("/tmp/a.md", 34), "/tmp/a.md");
    let long = path_label("/var/folders/xy/some/deeply/nested/output/folder/itinerary.md", 34);
    assert_eq!(long.chars().count(), 34);
    assert!(long.starts_with("/var/folder") && long.ends_with("folder/itinerary.md") && long.contains('…'), "{long}");
}

#[test]
fn a_files_type_comes_from_its_name_on_every_platform() {
    for (value, want) in [
        (r"\\?\C:\Users\a\trip-output\itinerary.md", Some("md")),
        (r"C:\trip\budget.csv", Some("csv")),
        ("/home/a/trip/rail-pass.pdf", Some("pdf")),
        ("https://example.com/maps/kyoto.png?size=2#top", Some("png")),
        ("https://example.com/v1.2/download", None),
        (r"\\?\C:\trip.d\README", None),
    ] {
        assert_eq!(extension(value), want, "{value}");
    }
}

#[test]
fn downloading_a_local_image_to_its_original_path_preserves_its_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let original = b"original image bytes";
    std::fs::write(&source, original).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    let saved = save_with(&artifact, |title, name| {
        assert_eq!(title, "Download");
        assert_eq!(name, "image.png");
        Ok(Some(source.clone()))
    })
    .unwrap();

    assert_eq!(saved, Some(source.clone()));
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn downloading_a_relative_image_to_its_absolute_path_preserves_its_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let original = b"relative image bytes";
    std::fs::write(&source, original).unwrap();
    let mut artifact = item(Kind::Image, "./image.png");
    artifact.base_dir = directory.path().to_owned();

    save_with(&artifact, |_, _| Ok(Some(source.clone()))).unwrap();

    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn downloading_a_local_image_to_a_hard_link_preserves_its_identity() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let destination = directory.path().join("linked.png");
    let original = b"hard linked image bytes";
    std::fs::write(&source, original).unwrap();
    std::fs::hard_link(&source, &destination).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    save_with(&artifact, |_, _| Ok(Some(destination.clone()))).unwrap();

    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert_eq!(std::fs::read(&destination).unwrap(), original);
    assert!(same_file::is_same_file(source, destination).unwrap());
}

#[cfg(unix)]
#[test]
fn downloading_a_local_image_to_a_symlink_preserves_the_link() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let destination = directory.path().join("linked.png");
    let original = b"symbolically linked image bytes";
    std::fs::write(&source, original).unwrap();
    std::os::unix::fs::symlink(&source, &destination).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    save_with(&artifact, |_, _| Ok(Some(destination.clone()))).unwrap();

    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert_eq!(std::fs::read(&destination).unwrap(), original);
    assert!(
        std::fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(same_file::is_same_file(source, destination).unwrap());
}

#[cfg(unix)]
#[test]
fn downloading_a_local_image_through_a_directory_alias_preserves_its_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let alias = directory.path().join("alias");
    let original = b"aliased image bytes";
    std::fs::write(&source, original).unwrap();
    std::os::unix::fs::symlink(directory.path(), &alias).unwrap();
    let destination = alias.join("image.png");
    let artifact = item(Kind::Image, source.to_str().unwrap());

    save_with(&artifact, |_, _| Ok(Some(destination.clone()))).unwrap();

    assert_eq!(std::fs::read(source).unwrap(), original);
    assert_eq!(std::fs::read(destination).unwrap(), original);
}

#[test]
fn downloads_are_staged_beside_the_chosen_destination() {
    let directory = tempfile::tempdir().unwrap();
    for (destination, parent) in [
        (directory.path().join("image.png"), directory.path()),
        (Path::new("image.png").to_owned(), Path::new(".")),
    ] {
        let staged = stage_download(&destination).unwrap();
        assert!(same_file::is_same_file(staged.path().parent().unwrap(), parent).unwrap());
    }
}

#[test]
fn downloading_a_local_image_replaces_a_distinct_file_with_the_original_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let destination = directory.path().join("download.png");
    let original = b"downloaded image bytes";
    std::fs::write(&source, original).unwrap();
    std::fs::write(&destination, b"previous download").unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    let saved = save_with(&artifact, |_, _| Ok(Some(destination.clone()))).unwrap();

    assert_eq!(saved, Some(destination.clone()));
    assert_eq!(std::fs::read(source).unwrap(), original);
    assert_eq!(std::fs::read(destination).unwrap(), original);
}

#[test]
fn downloading_a_local_image_creates_a_distinct_copy() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let destination = directory.path().join("download.png");
    let original = b"new download bytes";
    std::fs::write(&source, original).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    let saved = save_with(&artifact, |_, _| Ok(Some(destination.clone()))).unwrap();

    assert_eq!(saved, Some(destination.clone()));
    assert_eq!(std::fs::read(source).unwrap(), original);
    assert_eq!(std::fs::read(destination).unwrap(), original);
}

#[test]
fn downloading_an_image_path_that_is_a_directory_fails() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    std::fs::create_dir(&source).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    let error = save_with(&artifact, |_, _| Ok(Some(source.clone()))).unwrap_err();

    assert_eq!(error, "The path points to a folder, not a file.");
    assert!(source.is_dir());
}

#[test]
fn a_sensitive_file_is_neither_opened_decoded_nor_downloaded_but_an_ordinary_one_is() {
    let directory = tempfile::tempdir().unwrap();
    let secret = directory.path().join(".env");
    let ordinary = directory.path().join("render.png");
    for path in [&secret, &ordinary] { std::fs::write(path, b"fixture").unwrap(); }
    let refused = item(Kind::File, secret.to_str().unwrap());
    let allowed = item(Kind::File, ordinary.to_str().unwrap());
    let index = model::Index { artifacts: vec![refused.clone(), allowed.clone()], ..Default::default() };
    let mut library = Artifacts { index: Some(index.into()), ..Default::default() };
    let blocked = ".env files are blocked because they commonly contain secrets.";

    match update(&mut library, Msg::OpenItem(refused.id.clone())).1 {
        Some(Effect::Notice(text, true)) => assert_eq!(text, format!("Open failed: {blocked}")),
        _ => panic!("a sensitive file must not be opened"),
    }
    match update(&mut library, Msg::OpenItem(allowed.id.clone())).1 {
        Some(Effect::OpenFile(path)) => assert_eq!(path.canonicalize().unwrap(), ordinary.canonicalize().unwrap()),
        _ => panic!("an ordinary file opens"),
    }
    assert_eq!(image_bytes(&item(Kind::Image, secret.to_str().unwrap())).unwrap_err(), blocked);
    assert_eq!(image_bytes(&item(Kind::Image, ordinary.to_str().unwrap())).unwrap(), b"fixture");
    assert_eq!(save_with(&refused, |_, _| panic!("no save dialog for a refused file")).unwrap_err(), blocked);
}

#[test]
fn an_unresolved_data_root_blocks_open_thumbnails_download_and_preview_alike() {
    // The data root comes from the process environment, and an empty one cannot be resolved.
    if !crate::interaction_tests::in_profile_with(&[("MERCURY_DATA_DIR", "")]) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let ordinary = directory.path().join("render.png");
    std::fs::write(&ordinary, b"fixture").unwrap();
    let file = item(Kind::File, ordinary.to_str().unwrap());
    let index = model::Index { artifacts: vec![file.clone()], ..Default::default() };
    let mut library = Artifacts { index: Some(index.into()), ..Default::default() };
    let unchecked = "Protected locations could not be checked, so this file is blocked.";

    match update(&mut library, Msg::OpenItem(file.id.clone())).1 {
        Some(Effect::Notice(text, true)) => assert_eq!(text, format!("Open failed: {unchecked}")),
        _ => panic!("no file opens while the protected locations are unknown"),
    }
    assert_eq!(image_bytes(&item(Kind::Image, ordinary.to_str().unwrap())).unwrap_err(), unchecked);
    assert_eq!(save_with(&file, |_, _| panic!("no save dialog for a blocked file")).unwrap_err(), unchecked);
    assert_eq!(super::super::preview(&file).err().unwrap(), unchecked);
}

#[test]
fn cancelling_a_local_image_download_preserves_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let original = b"cancelled image bytes";
    std::fs::write(&source, original).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    assert_eq!(save_with(&artifact, |_, _| Ok(None)).unwrap(), None);

    assert_eq!(std::fs::read(source).unwrap(), original);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn downloading_an_inline_image_writes_its_decoded_bytes() {
    use base64::Engine;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("picked.png");
    let bytes = b"inline png bytes";
    let value = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes));
    let artifact = item(Kind::Image, &value);

    let saved = save_with(&artifact, |_, name| {
        assert_eq!(name, "image.png");
        Ok(Some(destination.clone()))
    })
    .unwrap();

    assert_eq!(saved, Some(destination.clone()));
    assert_eq!(std::fs::read(destination).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn an_unreadable_existing_destination_is_reported_not_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("image.png");
    let destination = directory.path().join("locked.png");
    std::fs::write(&source, b"new bytes").unwrap();
    std::fs::write(&destination, b"kept bytes").unwrap();
    std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o000)).unwrap();
    let artifact = item(Kind::Image, source.to_str().unwrap());

    let result = save_with(&artifact, |_, _| Ok(Some(destination.clone())));

    std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(result.is_err(), "comparing against the existing file failed, so nothing is replaced");
    assert_eq!(std::fs::read(destination).unwrap(), b"kept bytes");
}

#[test]
fn a_bare_file_name_downloads_into_the_working_folder() {
    crate::interaction_tests::isolated_ui_test(|| {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("image.png");
        std::fs::write(&source, b"bare name bytes").unwrap();
        let folder = directory.path().join("downloads");
        std::fs::create_dir(&folder).unwrap();
        std::env::set_current_dir(&folder).unwrap();
        let artifact = item(Kind::Image, source.to_str().unwrap());

        save_with(&artifact, |_, _| Ok(Some(PathBuf::from("saved.png")))).unwrap();

        assert_eq!(std::fs::read(folder.join("saved.png")).unwrap(), b"bare name bytes");
    });
}

#[test]
fn a_download_is_staged_beside_its_destination() {
    let folder = tempfile::tempdir().unwrap();
    let destination = folder.path().join("report.pdf");
    assert_eq!(staging_dir(&destination), folder.path(), "an explicit folder stages on its own filesystem");
    assert_eq!(staging_dir(Path::new("report.pdf")), Path::new("."), "a bare filename stages in the working directory");
    let staged = stage_download(&destination).unwrap();
    assert_eq!(staged.path().parent(), Some(folder.path()));
}
