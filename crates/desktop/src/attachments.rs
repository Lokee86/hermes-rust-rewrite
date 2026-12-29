//! Files the user chose in the composer. Drafts belong to a single native chat.
use crate::i18n::tr;
use mercury_engine::Attachment;
use iced::widget::{button, column, row, text};
use iced::{Alignment, Element};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[cfg(feature = "video-frames")]
mod video;
#[cfg(test)]
#[cfg(feature = "video-frames")]
mod video_tests;

#[cfg(feature = "video-frames")]
use {
    crate::{Mercury, Message, Screen, connections},
    iced::Task,
    mercury_engine::{CancellationToken, MAX_ATTACHMENTS},
    mercury_video_plugin::Storyboard,
    uuid::Uuid,
    video::Request,
};

#[derive(Clone)]
pub(super) enum Selection {
    File(Attachment),
    #[cfg(feature = "pdf-pages")]
    Pages(Vec<(Attachment, std::sync::Arc<[u8]>)>),
}

#[derive(Clone)]
pub(super) enum Action {
    Choose,
    #[cfg(feature = "video-frames")]
    VideoReady(Request, Result<Storyboard, String>),
    #[cfg(feature = "video-frames")]
    CancelVideo(Uuid),
    Selected(String, u64, u64, Result<Option<PathBuf>, String>),
    Drop(PathBuf),
    /// A clipboard image: `Drop` plus removing the temporary copy the paste wrote.
    Pasted(PathBuf),
    Captured(String, u64, u64, Result<Selection, String>),
    Remove(usize),
}
impl Action {
    fn discard_paste(self) {
        if let Self::Pasted(path) = self { let _ = std::fs::remove_file(path); }
    }
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Attachment action")
    }
}

// Keep preview provenance in the draft. Only the underlying Attachment goes to the gateway.
#[derive(serde::Deserialize, serde::Serialize)]
struct SavedFile {
    #[serde(flatten)]
    file: Attachment,
    #[serde(skip_serializing_if = "Option::is_none")]
    video_preview: Option<bool>,
}

#[derive(Default)]
pub(super) struct DraftFiles {
    pub(super) files: Vec<Attachment>,
    pub(super) pending: usize,
    // Rendering can be disabled or temporarily unavailable. Keep the saved origin either way.
    saved: Vec<SavedFile>,
    #[cfg(feature = "video-frames")]
    previews: Vec<(Attachment, iced::widget::image::Handle)>,
    #[cfg(feature = "video-frames")]
    pub(super) video: Option<(uuid::Uuid, tokio_util::sync::DropGuard)>,
    /// Prevent a picker or drop from starting a capture before the archive reply arrives.
    pub(super) archive_pending: Option<(String, u64)>,
    /// A file picker open for this chat. Archiving waits for it, so its choice is never dropped.
    pub(super) picking: Option<(String, u64)>,
}

/// Whether `slot` belongs to this chat in this run (a reopened chat starts a new run).
fn held_for(slot: &Option<(String, u64)>, owner: &str, epoch: u64) -> bool {
    slot.as_ref().is_some_and(|(id, original_epoch)| id == owner && *original_epoch == epoch)
}

impl DraftFiles {
    pub(super) fn load(directory: &Path) -> Result<Self, String> {
        let bytes = match fs::read(directory.join("draft-attachments.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.to_string()),
        };
        if bytes.len() > 128 * 1024 {
            return Err(tr("Invalid attachment draft").into());
        }
        let saved: Vec<SavedFile> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let files: Vec<_> = saved.iter().map(|entry| entry.file.clone()).collect();
        Attachment::validate_set(&files).map_err(|e| e.to_string())?;
        Ok(Self {
            #[cfg(feature = "video-frames")]
            previews: video::previews(directory, &saved),
            saved,
            files,
            ..Self::default()
        })
    }
    pub(super) fn picking(&self, owner: &str, epoch: u64) -> bool { held_for(&self.picking, owner, epoch) }
    pub(super) fn archiving(&self, owner: &str, epoch: u64) -> bool { held_for(&self.archive_pending, owner, epoch) }
    pub(super) fn replace(&mut self, dir: &Path, files: Vec<Attachment>) -> Result<(), String> {
        self.store(dir, files, None)
    }

    fn store(
        &mut self,
        dir: &Path,
        files: Vec<Attachment>,
        new_preview: Option<&Attachment>,
    ) -> Result<(), String> {
        Attachment::validate_set(&files).map_err(|e| e.to_string())?;
        let saved: Vec<_> = files
            .iter()
            .map(|file| SavedFile {
                file: file.clone(),
                video_preview: if Some(file) == new_preview {
                    Some(true)
                } else if let Some(entry) = self.saved.iter().find(|entry| entry.file == *file) {
                    entry.video_preview
                } else {
                    (file.media_type == "image/jpeg").then_some(false)
                },
            })
            .collect();
        let mut temp = NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut temp, &saved).map_err(|e| e.to_string())?;
        temp.flush()
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|e| e.to_string())?;
        temp.persist(dir.join("draft-attachments.json"))
            .map_err(|e| e.to_string())?;
        #[cfg(feature = "video-frames")]
        self.previews.retain(|(file, _)| files.contains(file));
        self.saved = saved;
        self.files = files;
        Ok(())
    }
    fn append(&mut self, dir: &Path, selection: Selection) -> Result<(), String> {
        let batch = match selection {
            Selection::File(file) => vec![file],
            #[cfg(feature = "pdf-pages")]
            Selection::Pages(pages) => document::admit(dir, &self.files, pages).map_err(|e| format!("{e:#}"))?,
        };
        let mut files = self.files.clone();
        for file in batch {
            if !files.contains(&file) {
                files.push(file);
            }
        }
        if files != self.files {
            self.replace(dir, files)?;
        }
        Ok(())
    }

    #[cfg(feature = "video-frames")]
    fn preview_for(&self, file: &Attachment) -> Option<&iced::widget::image::Handle> {
        self.previews
            .iter()
            .find_map(|(saved, handle)| (saved == file).then_some(handle))
    }

    #[cfg(feature = "video-frames")]
    fn end_video(&mut self, job: Uuid) -> bool {
        // Dropping this job's guard cancels its decoder. A delayed click or
        // completion must not release the next job's slot.
        if self.video.take_if(|(id, _)| *id == job).is_none() { return false; }
        self.pending = self.pending.saturating_sub(1);
        true
    }

    pub(super) fn view(&self) -> Element<'_, Action> {
        let mut list = column![].spacing(2);
        #[cfg(feature = "video-frames")]
        if !self.previews.is_empty() {
            list = list.push(text(video::sampling_notice()).size(11));
        }
        for (index, file) in self.files.iter().enumerate() {
            #[cfg(feature = "video-frames")]
            if let Some(handle) = self.preview_for(file) {
                use iced::widget::{image, tooltip};
                list = list.push(tooltip(
                    image(handle.clone()).height(66),
                    image(handle.clone()).width(380),
                    tooltip::Position::Top,
                ));
            }
            list = list.push(
                row![
                    iced::widget::container(text(&file.name).size(12)).id(super::accessibility::ATTACHMENT),
                    button(text("×").size(13))
                        .padding([1, 5])
                        .on_press(Action::Remove(index))
                        .style(button::text)
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            );
        }
        if self.pending > 0 {
            list = list.push(iced::widget::container(text(tr("Adding attachment…")).size(11)).id(super::accessibility::ADDING));
        }
        #[cfg(feature = "video-frames")]
        if let Some((job, _)) = &self.video {
            list = list.push(button(text(tr("Cancel video preview")).size(12))
                .on_press(Action::CancelVideo(*job)).style(button::text));
        }
        #[cfg(feature = "video-frames")]
        if !self.previews.is_empty() {
            use iced::widget::{container, scrollable};
            return container(scrollable(list)).max_height(148).into();
        }
        list.into()
    }
}

/// Draft text that failed to reach its session folder. It stays here until a later save
/// succeeds, so switching chats or losing the editor buffer does not drop the user's words.
#[derive(Default)]
pub(super) struct DraftOutbox {
    pending: std::collections::HashMap<PathBuf, String>,
}

impl DraftOutbox {
    /// Try the write once; on failure keep the text for the next edit, load or snapshot.
    pub(super) fn persist(&mut self, directory: &Path, draft: &str) -> Result<(), String> {
        match write_draft(directory, draft) {
            Ok(()) => {
                self.pending.remove(directory);
                Ok(())
            }
            Err(error) => {
                self.pending.insert(directory.to_owned(), draft.to_owned());
                Err(error)
            }
        }
    }
    pub(super) fn pending(&self, directory: &Path) -> Option<&str> {
        self.pending.get(directory).map(String::as_str)
    }
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
    /// Retry every unsaved draft once; a failure keeps that draft for the next retry.
    pub(super) fn retry(&mut self) {
        let _ = self.flush();
    }
    /// Drop pending drafts beneath a cache directory that is being deliberately purged, while
    /// leaving every other chat's unsaved words in place.
    pub(super) fn retire_under(&mut self, root: &Path) {
        self.pending.retain(|directory, _| !directory.starts_with(root));
    }
    /// Write every unsaved draft once. A failed write stays pending and is reported, so a caller
    /// that must not lose words before exiting can keep its window open.
    pub(super) fn flush(&mut self) -> Result<(), String> {
        let pending: Vec<_> = self
            .pending
            .iter()
            .map(|(directory, draft)| (directory.clone(), draft.clone()))
            .collect();
        let mut failure = None;
        for (directory, draft) in pending {
            match write_draft(&directory, &draft) {
                Ok(()) => { self.pending.remove(&directory); }
                Err(error) => { failure.get_or_insert(error); }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

/// Write or clear one chat's saved draft. Empty text removes the file so an emptied draft
/// does not come back on reopen.
pub(super) fn write_draft(directory: &Path, draft: &str) -> Result<(), String> {
    let path = directory.join("draft.txt");
    if draft.trim().is_empty() {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    } else {
        let temp = directory.join("draft.tmp");
        fs::write(&temp, draft).map_err(|e| e.to_string())?;
        fs::rename(temp, path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The clipboard's image, written to a PNG the attachment pipeline captures like a picked file.
/// `Ok(None)` when the clipboard holds no image (the composer then pastes its text).
///
/// An unusable clipboard (no display, a Wayland session without the data-control protocol) answers
/// `Ok(None)` too, on purpose: Ctrl+V must not raise a banner where the text editor's own paste is
/// still the right answer, and the editor pastes text without this function.
#[cfg_attr(test, mutants::skip)]
pub(super) fn clipboard_image() -> Result<Option<PathBuf>, String> {
    let Ok(mut clipboard) = arboard::Clipboard::new() else { return Ok(None) };
    let Ok(image) = clipboard.get_image() else { return Ok(None) };
    let buffer = image::RgbaImage::from_raw(image.width as u32, image.height as u32, image.bytes.into_owned())
        .ok_or(tr("The clipboard image is malformed"))?;
    let mut file = tempfile::Builder::new().prefix("mercury-paste-").suffix(".png").tempfile()
        .map_err(|error| crate::tr_format!("Could not create the pasted image: {error}", "无法创建粘贴的图片：{error}", "無法建立貼上的圖片：{error}"))?;
    buffer.write_to(file.as_file_mut(), image::ImageFormat::Png)
        .map_err(|error| crate::tr_format!("Could not save the pasted image: {error}", "无法保存粘贴的图片：{error}", "無法儲存貼上的圖片：{error}"))?;
    let (_, path) = file.keep().map_err(|error| crate::tr_format!("Could not keep the pasted image: {error}", "无法保留粘贴的图片：{error}", "無法保留貼上的圖片：{error}"))?;
    Ok(Some(path))
}

pub(super) fn choose() -> Result<Option<PathBuf>, String> {
    crate::picker::choose(tr("Attach a file"),false)
}

async fn capture_selection(
    directory: PathBuf, path: PathBuf, existing: Vec<Attachment>,
) -> anyhow::Result<Selection> {
    #[cfg(feature = "pdf-pages")]
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf")) {
        return document::capture(path, existing).await;
    }
    #[cfg(not(feature = "pdf-pages"))]
    let _ = existing;
    tokio::task::spawn_blocking(move || Attachment::capture(&directory, &path).map(Selection::File)).await?
}

#[cfg(feature = "pdf-pages")]
mod document;

impl super::Mercury {
    pub(super) fn picking_file(&self) -> bool {
        self.current.as_ref().is_some_and(|chat| self.draft_files.picking(&chat.id, self.run_id))
    }

    pub(super) fn can_attach_file(&self) -> bool {
        self.screen == super::Screen::Chat && !self.onboarding.open && self.slash.history_busy != Some(self.run_id) && self.current.as_ref().is_some_and(|chat| {
            !self.draft_files.picking(&chat.id, self.run_id) && !self.draft_files.archiving(&chat.id, self.run_id)
        })
    }

    fn selected_file(
        &mut self,
        owner: String,
        epoch: u64,
        draft: u64,
        result: Result<Option<PathBuf>, String>,
    ) -> iced::Task<super::Message> {
        if self.current.as_ref().is_none_or(|chat| chat.id != owner) || epoch != self.run_id || draft != self.draft_epoch {
            return iced::Task::none();
        }
        self.draft_files.picking = None;
        match result {
            Ok(Some(path)) => return self.attachment_action(Action::Drop(path)),
            Err(e) => self.error(e),
            Ok(None) => {}
        }
        iced::Task::none()
    }

    fn capture_block(&self, id: &str, epoch: u64) -> Option<&'static str> {
        if self.slash.history_busy == Some(epoch) {
            return Some(tr("Wait for the chat history update to finish."));
        }
        self.draft_files.archiving(id, epoch).then(|| tr("Wait for this chat to finish archiving before adding an attachment."))
    }

    pub(super) fn attachment_action(&mut self, action: Action) -> iced::Task<super::Message> {
        use super::Message;
        use iced::Task;
        let Some(chat) = self.current.as_ref() else {
            action.discard_paste();
            return Task::none();
        };
        let id = chat.id.clone();
        let directory = chat.directory.clone();
        let epoch = self.run_id;
        if matches!(action, Action::Choose | Action::Drop(_) | Action::Pasted(_))
            && let Some(reason) = self.capture_block(&id, epoch)
        {
            // A paste's copy is ours to remove: nothing will capture it now.
            action.discard_paste();
            self.note(reason);
            return Task::none();
        }
        match action {
            #[cfg(feature = "video-frames")]
            Action::Drop(path) if video::is_mp4(&path) => return start_video(self, path),
            #[cfg(feature = "video-frames")]
            Action::VideoReady(request, result) => finish_video(self, request, result),
            #[cfg(feature = "video-frames")]
            Action::CancelVideo(job) => { self.draft_files.end_video(job); }
            Action::Choose => {
                self.attach_menu = false;
                // One picker at a time: a second would replace the marker that holds archiving.
                if self.draft_files.picking(&id, epoch) { return Task::none(); }
                self.draft_files.picking = Some((id.clone(), epoch));
                let draft = self.draft_epoch;
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(choose)
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r)
                    },
                    move |result| Message::Attachment(Action::Selected(id.clone(), epoch, draft, result)),
                );
            }
            Action::Selected(owner, original_epoch, original_draft, result) => {
                return self.selected_file(owner, original_epoch, original_draft, result);
            }
            Action::Drop(path) => {
                if self.screen != super::Screen::Chat {
                    return Task::none();
                }
                if self.draft_files.files.len() + self.draft_files.pending >= 8 {
                    self.error(tr("Attach up to eight files per message"));
                    return Task::none();
                }
                self.draft_files.pending += 1;
                let draft = self.draft_epoch;
                let existing = self.draft_files.files.clone();
                return Task::perform(
                    async move {
                        capture_selection(directory, path, existing).await.map_err(|e| format!("{e:#}"))
                    },
                    move |result| Message::Attachment(Action::Captured(id.clone(), epoch, draft, result)),
                );
            }
            Action::Pasted(path) => {
                if self.screen != super::Screen::Chat {
                    let _ = std::fs::remove_file(path);
                    return Task::none();
                }
                if self.draft_files.files.len() + self.draft_files.pending >= 8 {
                    let _ = std::fs::remove_file(path);
                    self.error(tr("Attach up to eight files per message"));
                    return Task::none();
                }
                self.draft_files.pending += 1;
                let draft = self.draft_epoch;
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let captured = Attachment::capture(&directory, &path).map_err(|e| format!("{e:#}"));
                            let _ = std::fs::remove_file(&path);
                            captured.map(Selection::File)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r)
                    },
                    move |result| Message::Attachment(Action::Captured(id.clone(), epoch, draft, result)),
                );
            }
            Action::Captured(owner, original_epoch, original_draft, result) => {
                if owner != id || original_epoch != epoch || original_draft != self.draft_epoch {
                    return Task::none();
                }
                self.draft_files.pending = self.draft_files.pending.saturating_sub(1);
                match result {
                    Ok(batch) => {
                        if let Err(e) = self.draft_files.append(&directory, batch) {
                            self.error(e);
                        }
                    }
                    Err(e) => self.error(e),
                }
            }
            Action::Remove(index) => {
                if index < self.draft_files.files.len() {
                    let mut files = self.draft_files.files.clone();
                    files.remove(index);
                    if let Err(e) = self.draft_files.replace(&directory, files) {
                        self.error(e);
                    }
                }
            }
        }
        Task::none()
    }
}

#[cfg(feature = "video-frames")]
fn admit_video(
    draft: &mut DraftFiles,
    directory: &Path,
    sheet: Storyboard,
) -> anyhow::Result<()> {
    let name = format!("video-{}-frames-no-audio.jpg", sheet.frames);
    let preview = Attachment::preview_bytes(name.clone(), &sheet.jpeg)?;
    let mut files = draft.files.clone();
    let duplicate = files.contains(&preview);
    if !duplicate {
        Attachment::validate_group(files.iter().chain(std::iter::once(&preview)))?;
    }
    // Recapture duplicates too. This repairs missing or damaged blobs.
    let file = Attachment::capture_bytes(directory, name, &sheet.jpeg)?;
    if !duplicate {
        files.push(file);
    }
    // A regular JPEG may already have this exact name and content. Record the explicit preview.
    draft
        .store(directory, files, Some(&preview))
        .map_err(anyhow::Error::msg)?;
    draft.previews.retain(|(saved, _)| saved != &preview);
    draft.previews.push((
        preview,
        iced::widget::image::Handle::from_bytes(sheet.jpeg.to_vec()),
    ));
    Ok(())
}

#[cfg(feature = "video-frames")]
fn video_eligible(app: &Mercury) -> bool {
    app.connections.config.mode == connections::Mode::Local
        && !app.chat.is_remote()
        && matches!(
            app.models.selected_image_support(&app.config),
            Some((_, true))
        )
}

#[cfg(feature = "video-frames")]
fn start_video(app: &mut Mercury, path: PathBuf) -> Task<Message> {
    let Some(chat) = app.current.as_ref() else {
        return Task::none();
    };
    if app.screen != Screen::Chat {
        return Task::none();
    }
    if !video_eligible(app) {
        app.error(tr("Select a local gateway and a model with confirmed image support before attaching an MP4."));
        return Task::none();
    }
    if app.draft_files.video.is_some() {
        app.note(tr("Wait for the current video preview to finish."));
        return Task::none();
    }
    if app.draft_files.files.len() + app.draft_files.pending >= MAX_ATTACHMENTS {
        app.error(tr("Attach up to eight files per message"));
        return Task::none();
    }
    let request = Request {
        job: Uuid::new_v4(),
        session: chat.id.clone(),
        epoch: app.run_id,
        draft: app.draft_epoch,
        owner: app.catalog_owner(),
        model: app.config.model.clone(),
        group: app.models.options.provider_group.clone(),
    };
    let cancel = CancellationToken::new();
    app.draft_files.pending += 1;
    app.draft_files.video = Some((request.job, cancel.clone().drop_guard()));
    Task::perform(
        async move { video::prepare(path, cancel).await.map_err(|e| format!("{e:#}")) },
        move |result| Message::Attachment(Action::VideoReady(request.clone(), result)),
    )
}

#[cfg(feature = "video-frames")]
fn finish_video(app: &mut Mercury, request: Request, result: Result<Storyboard, String>) {
    if !app.draft_files.end_video(request.job) { return; }
    let Some(chat) = app.current.as_ref() else {
        return;
    };
    if chat.id != request.session || app.run_id != request.epoch || app.draft_epoch != request.draft
    {
        return;
    }
    if !video_eligible(app)
        || app.catalog_owner() != request.owner
        || app.config.model != request.model
        || app.models.options.provider_group != request.group
    {
        app.error(tr("The model changed. Attach the video again."));
        return;
    }
    let directory = chat.directory.clone();
    match result.and_then(|sheet| {
        admit_video(&mut app.draft_files, &directory, sheet).map_err(|e| format!("{e:#}"))
    }) {
        Ok(()) => app.note(video::sampling_notice()),
        Err(error) => app.error(error),
    }
}

pub(super) fn drop_event(
    event: iced::Event,
    _status: iced::event::Status,
    _window: iced::window::Id,
) -> Option<super::Message> {
    if let iced::Event::Window(iced::window::Event::FileDropped(path)) = event {
        Some(super::Message::Attachment(Action::Drop(path)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Mercury, Message};
    use iced::widget::text_editor;
    use serde_json::json;

    fn open_chat(app: &mut Mercury, title: &str) -> mercury_library::SessionSummary {
        let summary = app.library.as_ref().unwrap().create_session(None, Some(title)).unwrap();
        app.open_gateway_chat(summary.clone());
        app.chat.ready = true;
        app.chat.tasks.clear();
        summary
    }

    #[tokio::test]
    async fn a_file_selection_still_captures_ordinary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        fs::write(&path, "hello").unwrap();
        let file = capture_selection(dir.path().to_owned(), path, Vec::new()).await.unwrap();
        let mut draft = DraftFiles::default();
        draft.append(dir.path(), file).unwrap();
        let files = draft.files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "note.txt");
        files[0].validate_snapshot(dir.path()).unwrap();
    }

    #[cfg(feature = "pdf-pages")]
    #[tokio::test]
    async fn a_broken_pdf_is_never_attached_as_the_original_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.PDF");
        fs::write(&path, b"%PDF-incomplete").unwrap();
        let original = Attachment::preview_bytes("broken.PDF".into(), b"%PDF-incomplete").unwrap();
        assert!(capture_selection(dir.path().to_owned(), path, vec![]).await.is_err());
        assert!(!original.blob_path(dir.path()).exists());
    }

    #[cfg(feature = "pdf-pages")]
    #[test]
    fn a_page_batch_is_published_once_in_document_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut draft = DraftFiles::default();
        let pages = (1..=2).map(|n| {
            let bytes = [b"\x89PNG\r\n\x1a\n".as_slice(), &[n]].concat();
            let file = Attachment::preview_bytes(format!("doc.pdf.page-{n}.png"), &bytes).unwrap();
            (file, bytes.into())
        }).collect();
        let selection = Selection::Pages(pages);
        draft.append(dir.path(), selection.clone()).unwrap();
        draft.append(dir.path(), selection).unwrap();
        let saved = DraftFiles::load(dir.path()).unwrap();
        assert_eq!(saved.files, draft.files);
        assert_eq!(saved.files.len(), 2);
        for (i, file) in saved.files.iter().enumerate() {
            assert_eq!(file.name, format!("doc.pdf.page-{}.png", i + 1));
            assert_eq!(file.data(dir.path()).unwrap()[8], (i + 1) as u8);
        }
    }

    #[cfg(feature = "pdf-pages")]
    #[test]
    fn a_batch_that_no_longer_fits_leaves_the_saved_draft_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let file = |n| Attachment::capture_bytes(dir.path(), format!("{n}.txt"), b"hello").unwrap();
        let mut draft = DraftFiles::default();
        let previous: Vec<_> = (0..7).map(file).collect();
        draft.replace(dir.path(), previous.clone()).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        let page = |n| Attachment::preview_bytes(format!("{n}.png"), bytes).unwrap();
        let pages = (7..9).map(|n| (page(n), std::sync::Arc::from(bytes.as_slice()))).collect();
        assert!(draft.append(dir.path(), Selection::Pages(pages)).is_err());
        assert!(!page(7).blob_path(dir.path()).exists());
        assert_eq!(draft.files, previous);
        assert_eq!(DraftFiles::load(dir.path()).unwrap().files, previous);
    }

    #[test]
    fn archiving_the_current_chat_waits_for_its_loading_attachment() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Attachment draft");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Keep this draft attachment").unwrap();
            app.composer = text_editor::Content::with_text("Read this note");
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some());
            assert_eq!(app.draft_files.pending, 1);

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_none(), "no archive request can leave its capture behind");
            assert_eq!(app.current.as_ref().unwrap().id, chat.id);
            assert!(!app.library.as_ref().unwrap().session(&chat.id).unwrap().archived);

            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, app.draft_epoch, Ok(Selection::File(file.clone()))));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file.clone()]);

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            app.library.as_ref().unwrap().set_archived(&chat.id, true).unwrap();
            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, chat.id.clone(), true, Ok(json!({}))));
            assert!(app.current.as_ref().is_none_or(|current| current.id != chat.id));
            assert_eq!(app.draft_files.pending, 0);
            assert!(app.draft_files.files.is_empty());
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);
            assert_eq!(fs::read_to_string(chat.directory.join("draft.txt")).unwrap(), "Read this note");

            let next = open_chat(&mut app, "Next chat");
            assert_eq!(app.current.as_ref().unwrap().id, next.id, "the finished capture cannot stall the next chat");
        });
    }

    #[test]
    fn a_pasted_image_counts_while_it_loads() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _chat = open_chat(&mut app, "Paste counts");
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(path.clone()));
            assert!(iced_runtime::task::into_stream(out).is_some(), "a paste in the chat starts a capture");
            assert_eq!(app.draft_files.pending, 1, "the capture is counted while it loads");
        });
    }

    #[test]
    fn a_pending_attachment_blocks_composer_slash_commands_until_it_finishes() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _chat = open_chat(&mut app, "Pending attachment slash");
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();
            let _ = app.attachment_action(Action::Pasted(path));
            assert_eq!(app.draft_files.pending, 1);

            app.banner = None;
            let blocked = app.send_prompt("/version".into(), true);
            assert!(iced_runtime::task::into_stream(blocked).is_none(), "a pending attachment holds the slash command");
            assert!(
                app.banner.as_ref().is_some_and(|banner| banner.text.contains("Adding attachment")),
                "the pending attachment is named"
            );

            app.draft_files.pending = 0;
            let _ = app.send_prompt("/version".into(), true);
            assert!(
                app.banner.as_ref().is_some_and(|banner| banner.text.starts_with("Mercury ")),
                "the command runs once staging finishes"
            );

            app.banner = None;
            app.draft_files.pending = 1;
            let _ = app.send_prompt("/version".into(), false);
            assert!(
                app.banner.as_ref().is_some_and(|banner| banner.text.starts_with("Mercury ")),
                "another caller does not own this draft's pending attachment"
            );
        });
    }

    #[test]
    fn a_paste_counts_the_attachments_already_waiting_against_the_limit() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _chat = open_chat(&mut app, "Paste at the limit");
            let source = tempfile::tempdir().unwrap();
            let note = source.path().join("note.txt");
            fs::write(&note, "note").unwrap();
            // Completed files and pending captures share the eight-attachment limit.
            let waiting = Attachment::capture(&app.current.as_ref().unwrap().directory, &note)
                .expect("a text file staged into the chat's folder");
            app.draft_files.files = vec![waiting];
            app.draft_files.pending = 7;
            let paste = source.path().join("paste.png");
            fs::write(&paste, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(paste.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "a full message takes no more files");
            assert!(!paste.exists(), "and the paste's copy is removed");
            assert_eq!(app.draft_files.pending, 7, "nothing new is counted");
        });
    }

    #[test]
    fn a_paste_outside_the_chat_screen_is_dropped_with_its_copy() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let _chat = open_chat(&mut app, "Paste elsewhere");
            app.screen = crate::Screen::Workspaces;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(path.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "an attachment belongs to the chat screen");
            assert!(!path.exists(), "and its copy is removed");
            assert_eq!(app.draft_files.pending, 0);
        });
    }

    #[test]
    fn a_paste_while_archiving_is_dropped_and_its_copy_removed() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Paste while archiving");
            app.draft_files.archive_pending = Some((chat.id.clone(), app.run_id));
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("paste.png");
            fs::write(&path, b"png").unwrap();

            let out = app.attachment_action(Action::Pasted(path.clone()));
            assert!(iced_runtime::task::into_stream(out).is_none(), "no capture starts while the chat archives");
            assert!(!path.exists(), "the paste's copy is removed");
            assert_eq!(app.draft_files.pending, 0);
        });
    }

    #[test]
    fn an_open_picker_holds_archiving_so_its_choice_stays_attached() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Picker open");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Chosen while Archive was pressed").unwrap();
            let picker = app.attachment_action(Action::Choose);
            assert!(iced_runtime::task::into_stream(picker).is_some());

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_none(), "archiving waits for the open picker");
            assert_eq!(app.current.as_ref().unwrap().id, chat.id);
            assert!(!app.library.as_ref().unwrap().session(&chat.id).unwrap().archived);

            let capture = app.attachment_action(Action::Selected(chat.id.clone(), epoch, app.draft_epoch, Ok(Some(path.clone()))));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "the first choice is captured without picking again");
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, app.draft_epoch, Ok(Selection::File(file.clone()))));
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);

            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some(), "a closed picker no longer holds archiving");
        });
    }

    #[test]
    fn a_second_choose_while_the_picker_is_open_is_ignored() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Picker twice");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Chosen in the first picker").unwrap();
            assert!(iced_runtime::task::into_stream(app.attachment_action(Action::Choose)).is_some());
            assert!(iced_runtime::task::into_stream(app.attachment_action(Action::Choose)).is_none(), "no second picker opens");
            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_none(), "the open picker still holds archiving");

            let capture = app.attachment_action(Action::Selected(chat.id.clone(), epoch, app.draft_epoch, Ok(Some(path.clone()))));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "the one picker's choice is captured");
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, app.draft_epoch, Ok(Selection::File(file.clone()))));
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);
        });
    }

    #[test]
    fn attachment_availability_keeps_draft_and_parked_commands_independent() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            open_chat(&mut app, "Palette context");
            assert!(!app.palette_context().can_attach);
            app.onboarding.open = false;
            app.composer = text_editor::Content::with_text("   ");
            assert!(!app.palette_context().composer_has_text);
            app.composer = text_editor::Content::with_text("Unsaved draft");
            app.chat.pending_queue.push(crate::chat_view::Queued {
                id: "pending".into(), status: "queued".into(), text: "Later".into(), generation: 0,
            });
            let context = app.palette_context();
            assert!(context.can_attach && context.composer_has_text);
            assert!(!context.terminal_visible);
            app.right_pane = Some(crate::RightPane::Terminal);
            assert!(app.palette_context().terminal_visible);
            assert!(!context.queued);
            app.chat.pending_queue[0].status = "parked".into();
            assert!(app.palette_context().queued);
        });
    }

    #[test]
    fn keyboard_file_selection_uses_the_current_draft_and_cancel_keeps_it() {
        use crate::commands::{Command, Message as Palette};
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Keyboard attachment");
            app.onboarding.open = true;
            assert!(!app.palette_context().can_attach);
            app.onboarding.open = false;
            app.draft_files.archive_pending = Some((chat.id.clone(), app.run_id));
            assert!(!app.palette_context().can_attach);
            app.draft_files.archive_pending = None;
            app.composer = text_editor::Content::with_text("Unsaved draft");
            let _ = app.update(Message::OpenCommands);
            let _ = app.update(Message::Commands(Palette::Query("attach file".into())));
            assert_eq!(app.commands.selected_command(), Some(Command::AttachFile));
            use iced::keyboard::{self, Key, key::{Named, NativeCode, Physical}};
            let enter = keyboard::Event::KeyPressed {
                key: Key::Named(Named::Enter), modified_key: Key::Named(Named::Enter),
                physical_key: Physical::Unidentified(NativeCode::Unidentified),
                location: keyboard::Location::Standard, modifiers: keyboard::Modifiers::empty(),
                text: None, repeat: false,
            };
            let _ = app.dispatch_keyboard(enter.clone(), iced::event::Status::Captured, iced::window::Id::unique());
            assert!(app.commands.is_open(), "an IME may own Enter");
            // Dropping the task keeps the native picker closed in this fixture.
            let _ = app.dispatch_keyboard(enter, iced::event::Status::Ignored, iced::window::Id::unique());
            assert!(!app.commands.is_open());
            assert!(app.draft_files.picking(&chat.id, app.run_id));
            assert!(!app.palette_context().can_attach);
            // A held Enter reaches the focused editor before the native picker opens.
            let _ = app.update(Message::Send);
            assert_eq!(app.composer.text(), "Unsaved draft");
            assert!(app.chat.tasks.is_empty());
            let _ = app.attachment_action(Action::Selected(chat.id.clone(), app.run_id, app.draft_epoch, Ok(None)));
            assert!(app.palette_context().can_attach);
            assert_eq!(app.composer.text(), "Unsaved draft");

            let _ = app.update(Message::OpenCommands);
            app.screen = crate::Screen::Provider;
            let _ = app.update(Message::Commands(Palette::Choose(Command::AttachFile)));
            assert!(app.commands.is_open());
            assert!(!app.draft_files.picking(&chat.id, app.run_id));
        });
    }

    #[test]
    fn a_cancelled_picker_releases_archiving() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Picker cancelled");
            let epoch = app.run_id;
            let _ = app.attachment_action(Action::Choose);
            let _ = app.attachment_action(Action::Selected(chat.id.clone(), epoch, app.draft_epoch, Ok(None)));
            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
        });
    }

    #[test]
    fn an_outstanding_archive_blocks_late_file_selection_until_failure() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Archive request");
            let epoch = app.run_id;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "The picker finished after Archive").unwrap();
            let archive = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            for action in [Action::Choose, Action::Drop(path.clone()), Action::Selected(chat.id.clone(), epoch, app.draft_epoch, Ok(Some(path.clone())))] {
                let capture = app.attachment_action(action);
                assert!(iced_runtime::task::into_stream(capture).is_none());
                assert_eq!(app.draft_files.pending, 0);
            }
            let duplicate = app.update_inner(Message::ArchiveSession(chat.id.clone(), true));
            assert!(iced_runtime::task::into_stream(duplicate).is_none());

            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, chat.id.clone(), true, Err("Archive unavailable".into())));
            assert_eq!(app.current.as_ref().unwrap().id, chat.id);
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "a failed archive releases the draft");
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id, epoch, app.draft_epoch, Ok(Selection::File(file.clone()))));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(DraftFiles::load(&chat.directory).unwrap().files, vec![file]);
        });
    }

    #[test]
    fn late_archive_and_capture_results_leave_the_next_chat_alone() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let first = open_chat(&mut app, "First chat");
            let old_epoch = app.run_id;
            let archive = app.update_inner(Message::ArchiveSession(first.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            let next = open_chat(&mut app, "Next chat");
            let epoch = app.run_id;
            assert_ne!(epoch, old_epoch);
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("next.txt");
            fs::write(&path, "The next chat owns this attachment").unwrap();
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some(), "switching releases the previous draft's archive fence");
            for result in [Ok(json!({})), Err("Late archive failure".into())] {
                let _ = app.update_inner(Message::CatalogSessionChanged(old_epoch, first.id.clone(), true, result));
                assert_eq!(app.current.as_ref().unwrap().id, next.id);
                assert_eq!(app.draft_files.pending, 1);
            }
            let file = Attachment::capture(&next.directory, &path).unwrap();
            for (owner, capture_epoch) in [(first.id.clone(), epoch), (next.id.clone(), old_epoch)] {
                let _ = app.attachment_action(Action::Captured(owner, capture_epoch, app.draft_epoch, Ok(Selection::File(file.clone()))));
                assert_eq!(app.draft_files.pending, 1);
                assert!(app.draft_files.files.is_empty());
            }
            let _ = app.attachment_action(Action::Captured(next.id.clone(), epoch, app.draft_epoch, Ok(Selection::File(file.clone()))));
            assert_eq!(app.draft_files.pending, 0);
            assert_eq!(DraftFiles::load(&next.directory).unwrap().files, vec![file]);

            let archive = app.update_inner(Message::ArchiveSession(next.id.clone(), true));
            assert!(iced_runtime::task::into_stream(archive).is_some());
            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, first.id, true, Err("Another chat's result".into())));
            let capture = app.attachment_action(Action::Drop(path));
            assert!(iced_runtime::task::into_stream(capture).is_none(), "another owner cannot release the current archive fence");
        });
    }

    #[test]
    fn restoring_the_current_chat_keeps_it_open_and_other_runs_change_nothing() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Archived chat");
            let epoch = app.run_id;
            app.current.as_mut().unwrap().archived = true;
            let restore = app.update_inner(Message::ArchiveSession(chat.id.clone(), false));
            assert!(iced_runtime::task::into_stream(restore).is_some());
            assert!(!app.draft_files.archiving(&chat.id, epoch), "restoring a chat is not archiving it");

            app.session_menu = Some(chat.id.clone());
            let _ = app.update_inner(Message::CatalogSessionChanged(epoch + 1, chat.id.clone(), false, Ok(json!({}))));
            assert_eq!(app.session_menu.as_deref(), Some(chat.id.as_str()), "a result from another run changes nothing");

            let _ = app.update_inner(Message::CatalogSessionChanged(epoch, chat.id.clone(), false, Ok(json!({}))));
            let current = app.current.as_ref().expect("the restored chat stays open");
            assert_eq!(current.id, chat.id);
            assert!(!current.archived);
            assert!(app.session_menu.is_none());
        });
    }

    #[test]
    fn draft_survives_reopen_and_removal_is_durable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attached.txt");
        fs::write(&path, "synthetic note").unwrap();
        let file = Attachment::capture(dir.path(), &path).unwrap();
        let mut draft = DraftFiles::load(dir.path()).unwrap();
        draft.replace(dir.path(), vec![file.clone()]).unwrap();
        assert_eq!(DraftFiles::load(dir.path()).unwrap().files, vec![file]);
        draft.replace(dir.path(), vec![]).unwrap();
        assert!(DraftFiles::load(dir.path()).unwrap().files.is_empty());
    }

    #[test]
    fn a_capture_from_a_replaced_draft_leaves_the_new_draft_alone() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = open_chat(&mut app, "Capture owner");
            let epoch = app.run_id;
            let draft = app.draft_epoch;
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("note.txt");
            fs::write(&path, "Pasted while the draft was open").unwrap();
            let capture = app.attachment_action(Action::Drop(path.clone()));
            assert!(iced_runtime::task::into_stream(capture).is_some());
            assert_eq!(app.draft_files.pending, 1);

            let _ = app.attachment_action(Action::Choose);
            assert!(app.draft_files.picking(&chat.id, epoch));
            app.advance_draft_epoch();
            assert!(!app.draft_files.picking(&chat.id, epoch));
            let _ = app.attachment_action(Action::Choose);
            for (owner, run, generation) in [
                (chat.id.clone(), epoch, draft),
                (chat.id.clone(), epoch.wrapping_add(1), app.draft_epoch),
                ("another-chat".into(), epoch, app.draft_epoch),
            ] {
                let stale = app.attachment_action(Action::Selected(owner, run, generation, Ok(Some(path.clone()))));
                assert!(iced_runtime::task::into_stream(stale).is_none());
                assert!(app.draft_files.picking(&chat.id, epoch), "the new picker stays open");
            }
            let file = Attachment::capture(&chat.directory, &path).unwrap();
            let _ = app.attachment_action(Action::Captured(chat.id.clone(), epoch, draft, Ok(Selection::File(file))));
            assert_eq!(app.draft_files.pending, 0, "the old capture cannot count against the new draft");
            assert!(app.draft_files.files.is_empty(), "and cannot join it");
        });
    }

    #[test]
    fn a_failed_draft_write_keeps_the_text_and_last_committed_file() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        let mut outbox = DraftOutbox::default();
        assert!(outbox.is_empty());
        outbox.persist(dir, "  committed  ").unwrap();
        assert!(outbox.is_empty());
        assert_eq!(fs::read_to_string(dir.join("draft.txt")).unwrap(), "  committed  ",
            "a non-empty draft keeps its surrounding spaces");
        outbox.persist(dir, "   ").unwrap();
        assert!(!dir.join("draft.txt").exists(), "a whitespace draft clears the file");
        outbox.persist(dir, "").unwrap();
        assert!(!dir.join("draft.txt").exists(), "clearing a missing file is not an error");
        outbox.persist(dir, "last committed").unwrap();

        fs::create_dir(dir.join("draft.tmp")).unwrap();
        let error = outbox.persist(dir, "unsaved words").unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(outbox.pending(dir), Some("unsaved words"), "the failed write stays in the outbox");
        assert_eq!(fs::read_to_string(dir.join("draft.txt")).unwrap(), "last committed",
            "the last committed draft stays readable");
        outbox.retry();
        assert_eq!(outbox.pending(dir), Some("unsaved words"), "a still-blocked retry keeps the draft");

        fs::remove_dir(dir.join("draft.tmp")).unwrap();
        outbox.retry();
        assert_eq!(outbox.pending(dir), None, "a successful retry releases the draft");
        assert_eq!(fs::read_to_string(dir.join("draft.txt")).unwrap(), "unsaved words");
        assert!(outbox.is_empty());
    }

    #[test]
    fn draft_outbox_retries_each_chat_once_and_keeps_only_the_blocked_ones() {
        let home = tempfile::tempdir().unwrap();
        let open = home.path().join("open");
        let blocked = home.path().join("blocked");
        fs::create_dir_all(&open).unwrap();
        fs::create_dir_all(&blocked).unwrap();
        fs::create_dir(blocked.join("draft.tmp")).unwrap();
        let mut outbox = DraftOutbox::default();
        outbox.persist(&open, "ready words").unwrap();
        fs::create_dir(open.join("draft.tmp")).unwrap();
        assert!(outbox.persist(&open, "ready words").is_err());
        assert!(outbox.persist(&blocked, "blocked words").is_err());
        assert_eq!(outbox.pending(&open), Some("ready words"));
        assert_eq!(outbox.pending(&blocked), Some("blocked words"));
        fs::remove_dir(open.join("draft.tmp")).unwrap();

        outbox.retry();
        assert_eq!(outbox.pending(&open), None, "the writable chat wrote once and cleared");
        assert_eq!(fs::read_to_string(open.join("draft.txt")).unwrap(), "ready words");
        assert_eq!(outbox.pending(&blocked), Some("blocked words"), "the blocked chat stays pending");
        assert!(!blocked.join("draft.txt").exists(), "the blocked chat wrote nothing");
        fs::remove_dir(blocked.join("draft.tmp")).unwrap();
        outbox.retry();
        assert!(outbox.is_empty());
        assert_eq!(fs::read_to_string(blocked.join("draft.txt")).unwrap(), "blocked words");
    }

    #[test]
    fn a_directory_at_the_draft_reports_write_and_clear_errors() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        fs::create_dir(dir.join("draft.txt")).unwrap();
        assert!(write_draft(dir, "new words").is_err(), "rename onto a directory fails");
        assert!(write_draft(dir, "").is_err(), "clearing a draft that is a directory fails");
    }

    #[test]
    fn draft_outbox_retire_under_keeps_sibling_paths() {
        let home = tempfile::tempdir().unwrap();
        let purge = home.path().join("gateway-views").join("k-one");
        let chat = purge.join("sessions").join("a");
        let sibling = home.path().join("gateway-views").join("k-one-extra").join("sessions").join("b");
        let other = home.path().join("gateway-views").join("k-two").join("sessions").join("c");
        let mut outbox = DraftOutbox::default();
        for (dir, text) in [(&chat, "purged"), (&sibling, "sibling"), (&other, "other")] {
            fs::create_dir_all(dir).unwrap();
            fs::create_dir(dir.join("draft.tmp")).unwrap();
            assert!(outbox.persist(dir, text).is_err());
            fs::remove_dir(dir.join("draft.tmp")).unwrap();
        }
        outbox.retire_under(&purge);
        assert_eq!(outbox.pending(&chat), None, "the purged cache's pending draft is retired");
        assert_eq!(outbox.pending(&sibling), Some("sibling"), "a sibling sharing a name prefix is not beneath the purge");
        assert_eq!(outbox.pending(&other), Some("other"), "another cache keeps its pending draft");
        outbox.flush().unwrap();
        assert!(!chat.join("draft.txt").exists(), "a retired draft is never rewritten");
        assert_eq!(fs::read_to_string(sibling.join("draft.txt")).unwrap(), "sibling");
        assert_eq!(fs::read_to_string(other.join("draft.txt")).unwrap(), "other");
    }
}
